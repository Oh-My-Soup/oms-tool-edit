//! What a patch does to files when it is stale, fails halfway, or names more than it should.

#![allow(clippy::expect_used, reason = "test code")]

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
};

use async_trait::async_trait;
use oms_contracts::{
    BranchId, LogicalCallId, RelativeResourcePath, ResourceHandleId, SessionId, ToolInvocation,
    TurnId,
};
use oms_sdk::{
    CancelSignal, EarlierSettled, HostCapProxy, HostFsListRequest, HostFsListResponse,
    HostFsReadRequest, HostFsReadResponse, HostFsRemoveRequest, HostFsRenameRequest,
    HostFsWriteRequest, HostFsWriteResponse, ProgressReporter, SdkError, Tool,
    ToolExecutionContext,
};
use oms_security_runtime::{BrokeredRoot, ConfinedFsCapBroker, LiveEpochFence};
use oms_tool_edit::{
    BackendError, EditStore, FileBackend, HashlineEditTool, PatchExecError, Rejection,
    apply_patch_transactional, file_hash,
};
use serde_json::json;

const DEFAULT_MODE: u32 = 0o644;

/// Files in memory, with a mode that only a rename or an overwrite keeps.
#[derive(Default)]
struct MemoryFiles {
    files: Mutex<BTreeMap<String, (Vec<u8>, u32)>>,
    /// Writes to this path fail, and with `stale_after_failure` every later change too.
    fail_write: Option<String>,
    stale_after_failure: bool,
    is_stale: Mutex<bool>,
    /// Another program saves `(path, bytes)` right after the path was read for the first time.
    save_after_read: Mutex<Option<(String, Vec<u8>)>>,
    ignores_case: bool,
}

impl MemoryFiles {
    fn new(files: &[(&str, &str)]) -> Self {
        let this = Self::default();
        for (path, text) in files {
            this.put(path, text, DEFAULT_MODE);
        }
        this
    }

    fn put(&self, path: &str, text: &str, mode: u32) {
        let mut files = self.files.lock().unwrap();
        files.insert(path.to_owned(), (text.as_bytes().to_vec(), mode));
    }

    fn text(&self, path: &str) -> Option<String> {
        let files = self.files.lock().unwrap();
        files
            .get(path)
            .map(|(bytes, _)| String::from_utf8(bytes.clone()).unwrap())
    }

    fn mode(&self, path: &str) -> Option<u32> {
        self.files.lock().unwrap().get(path).map(|(_, mode)| *mode)
    }

    fn paths(&self) -> Vec<String> {
        self.files.lock().unwrap().keys().cloned().collect()
    }

    fn key(&self, path: &RelativeResourcePath) -> String {
        if self.ignores_case {
            path.as_str().to_lowercase()
        } else {
            path.as_str().to_owned()
        }
    }

    fn check_fence(&self) -> Result<(), BackendError> {
        if *self.is_stale.lock().unwrap() {
            return Err(BackendError::Security(SdkError::StaleEpoch(
                "policy epoch advanced".to_owned(),
            )));
        }
        Ok(())
    }
}

#[async_trait]
impl FileBackend for MemoryFiles {
    async fn read_file(&self, path: &RelativeResourcePath) -> Result<Vec<u8>, BackendError> {
        let key = self.key(path);
        let mut files = self.files.lock().unwrap();
        let found = files
            .get(&key)
            .map(|(bytes, _)| bytes.clone())
            .ok_or_else(|| BackendError::NotFound(key.clone()));
        let mut pending = self.save_after_read.lock().unwrap();
        if pending.as_ref().is_some_and(|(target, _)| *target == key) {
            if let Some((_, bytes)) = pending.take() {
                files.insert(key, (bytes, DEFAULT_MODE));
            }
        }
        found
    }

    async fn write_file(
        &self,
        path: &RelativeResourcePath,
        content: Vec<u8>,
        _create_parents: bool,
        overwrite: bool,
    ) -> Result<(), BackendError> {
        self.check_fence()?;
        let key = self.key(path);
        if self.fail_write.as_ref() == Some(&key) {
            *self.is_stale.lock().unwrap() = self.stale_after_failure;
            self.check_fence()?;
            return Err(BackendError::Io("no space left on device".to_owned()));
        }
        let mut files = self.files.lock().unwrap();
        let mode = files.get(&key).map(|(_, mode)| *mode);
        if mode.is_some() && !overwrite {
            return Err(BackendError::AlreadyExists(key));
        }
        files.insert(key, (content, mode.unwrap_or(DEFAULT_MODE)));
        Ok(())
    }

    async fn remove_file(&self, path: &RelativeResourcePath) -> Result<(), BackendError> {
        self.check_fence()?;
        let key = self.key(path);
        let removed = self.files.lock().unwrap().remove(&key);
        removed.map(|_| ()).ok_or(BackendError::NotFound(key))
    }

    async fn rename_file(
        &self,
        from: &RelativeResourcePath,
        to: &RelativeResourcePath,
        _create_parents: bool,
        overwrite: bool,
    ) -> Result<(), BackendError> {
        self.check_fence()?;
        let (from, to) = (self.key(from), self.key(to));
        let mut files = self.files.lock().unwrap();
        if files.keys().any(|path| {
            to.strip_prefix(path.as_str())
                .is_some_and(|rest| rest.starts_with('/'))
        }) {
            return Err(BackendError::Io(format!("{to}: not a directory")));
        }
        if files.contains_key(&to) && !overwrite {
            return Err(BackendError::AlreadyExists(to));
        }
        let file = files.remove(&from).ok_or(BackendError::NotFound(from))?;
        files.insert(to, file);
        Ok(())
    }

    fn supports_remove_empty_dir(&self) -> bool {
        true
    }

    async fn remove_empty_dir(&self, path: &RelativeResourcePath) -> Result<(), BackendError> {
        self.check_fence()?;
        let prefix = format!("{}/", self.key(path));
        if self
            .files
            .lock()
            .unwrap()
            .keys()
            .any(|key| key.starts_with(&prefix))
        {
            return Err(BackendError::Io(format!(
                "{}: directory not empty",
                path.as_str()
            )));
        }
        Ok(())
    }
}

fn numbered_lines(count: u32) -> String {
    (1..=count)
        .map(|n| format!("line {n}\n"))
        .collect::<Vec<_>>()
        .concat()
}

/// Apply a patch in which `{path}` stands for the tag of the file at `path`.
async fn apply(files: &MemoryFiles, store: &EditStore, patch: &str) -> Result<String, String> {
    match run(files, store, patch).await {
        Ok(summary) => Ok(summary),
        Err(PatchExecError::Edit(error)) => Err(format!("{:?}: {}", error.kind, error.message)),
        Err(PatchExecError::Security(error)) => Err(error.to_string()),
    }
}

async fn run(
    files: &MemoryFiles,
    store: &EditStore,
    patch: &str,
) -> Result<String, PatchExecError> {
    let mut patch = patch.to_owned();
    for path in files.paths() {
        let text = files.text(&path).unwrap();
        patch = patch.replace(&format!("{{{path}}}"), &tag_of_next_read(&text));
    }
    apply_patch_transactional(&patch, files, store)
        .await
        .map(|outcome| outcome.rendered_summary)
}

fn text_of_next_read(content: &str) -> String {
    content
        .strip_prefix('\u{FEFF}')
        .unwrap_or(content)
        .replace("\r\n", "\n")
        .replace('\r', "\n")
}

fn tag_of_next_read(content: &str) -> String {
    file_hash(&text_of_next_read(content))
}

#[tokio::test]
async fn a_range_far_behind_the_file_is_refused_and_not_expanded() {
    let files = MemoryFiles::new(&[("a.txt", "one\ntwo\n")]);
    let store = EditStore::new();
    for body in [
        "PUT 1.=4294967295:\n+x",
        "PUT 4294967295.=4294967295:\n+x",
        "CUT 1.=4294967295",
        "CUT 1.=1 @r\nPUT 2.=4294967295 @r",
        "PUT >4294967295:\n+x",
    ] {
        let error = apply(&files, &store, &format!("[a.txt#{{a.txt}}]\n{body}\n"))
            .await
            .unwrap_err();
        assert!(error.starts_with("OutOfRange"), "{body}: {error}");
    }
    assert_eq!(files.text("a.txt").unwrap(), "one\ntwo\n");

    // One line behind the final newline is where editors show an empty last line.
    apply(&files, &store, "[a.txt#{a.txt}]\nPUT 2.=3:\n+TWO\n")
        .await
        .unwrap();
    assert_eq!(files.text("a.txt").unwrap(), "one\nTWO\n");
}

#[tokio::test]
async fn overlapping_edits_are_refused_also_across_sections_and_blocks() {
    let source = "fn a() {\n    1;\n}\n";
    let files = MemoryFiles::new(&[("a.rs", source), ("b.txt", "b\n")]);
    let store = EditStore::new();
    for patch in [
        "[a.rs#{a.rs}]\nPUT 1.=2:\n+x\nCUT 2.=3 @r\n",
        "[a.rs#{a.rs}]\nPUT 1*:\n+x\nCUT 2.=2 @r\n",
        "[a.rs#{a.rs}]\nCUT 1.=2 @r\n[b.txt#{b.txt}]\nPUT >$ @r\n[a.rs#{a.rs}]\nCUT 2.=2 @r\n",
    ] {
        let error = apply(&files, &store, patch).await.unwrap_err();
        assert!(error.starts_with("Overlap"), "{patch}: {error}");
    }
    assert_eq!(files.text("a.rs").unwrap(), source);
}

/// Two texts with the same tag.
fn colliding_texts() -> (String, String) {
    let mut by_tag = HashMap::new();
    (0..)
        .map(|n| format!("version {n}\nend\n"))
        .find_map(|text| {
            by_tag
                .insert(file_hash(&text), text.clone())
                .map(|earlier| (earlier, text))
        })
        .expect("16 bits collide")
}

#[tokio::test]
async fn a_tag_of_two_versions_that_were_read_is_not_taken_for_the_newer_one() {
    let (old, current) = colliding_texts();
    let files = MemoryFiles::new(&[("a.txt", &current)]);
    let store = EditStore::new();
    store.record_read("a.txt", &old, None);
    // The text of the old version is no longer kept after these.
    for n in 0..5 {
        store.record_read("a.txt", &format!("between {n}\n"), None);
    }
    store.record_read("a.txt", &current, None);
    store.record_read("a.txt", &current, None);

    let stale = "[a.txt#{a.txt}]\nPUT 1.=1:\n+mine\n";
    let error = apply(&files, &store, stale).await.unwrap_err();
    assert!(error.starts_with("TagMismatch"), "{error}");
    assert!(error.contains("Two versions of `a.txt`"), "{error}");
    assert!(error.contains(current.lines().next().unwrap()), "{error}");
    assert_eq!(files.text("a.txt").unwrap(), current);

    apply(&files, &store, stale).await.unwrap();
    assert_eq!(files.text("a.txt").unwrap(), "mine\nend\n");
}

#[tokio::test]
async fn another_version_with_the_same_tag_is_stale() {
    let (read, current) = colliding_texts();
    let files = MemoryFiles::new(&[("a.txt", &current)]);
    let store = EditStore::new();
    store.record_read("a.txt", &read, None);

    let patch = "[a.txt#{a.txt}]\nPUT 1.=1:\n+mine\n";
    let error = apply(&files, &store, patch).await.unwrap_err();
    assert!(error.starts_with("TagMismatch"), "{error}");
    assert!(error.contains("Two versions of `a.txt`"), "{error}");
    assert_eq!(files.text("a.txt").unwrap(), current);

    // The refusal showed the current lines, so the same patch is now meant for them.
    apply(&files, &store, patch).await.unwrap();
    assert_eq!(files.text("a.txt").unwrap(), "mine\nend\n");
}

#[tokio::test]
async fn a_save_between_check_and_write_is_kept() {
    let files = MemoryFiles::new(&[("a.txt", "a\n"), ("b.txt", "b\n")]);
    *files.save_after_read.lock().unwrap() =
        Some(("b.txt".to_owned(), b"saved by the user\n".to_vec()));
    let error = apply(
        &files,
        &EditStore::new(),
        "[a.txt#{a.txt}]\nPUT 1.=1:\n+A\n[b.txt#{b.txt}]\nPUT 1.=1:\n+B\n",
    )
    .await
    .unwrap_err();
    assert!(error.contains("`b.txt` changed while"), "{error}");
    assert_eq!(files.text("b.txt").unwrap(), "saved by the user\n");
    assert_eq!(files.text("a.txt").unwrap(), "a\n");
}

#[tokio::test]
async fn two_spellings_of_one_file_do_not_undo_each_other() {
    let files = MemoryFiles {
        ignores_case: true,
        ..MemoryFiles::new(&[("a.txt", "one\ntwo\n")])
    };
    let patch = "[A.txt#{a.txt}]\nPUT 1.=1:\n+ONE\n[a.txt#{a.txt}]\nPUT 2.=2:\n+TWO\n";
    let error = apply(&files, &EditStore::new(), patch).await.unwrap_err();
    assert!(error.contains("changed while"), "{error}");
    assert_eq!(files.text("a.txt").unwrap(), "one\ntwo\n");
}

#[tokio::test]
async fn a_rollback_that_fails_is_reported_with_a_security_error() {
    let files = MemoryFiles {
        fail_write: Some("b.txt".to_owned()),
        stale_after_failure: true,
        ..MemoryFiles::new(&[("a.txt", "a\n"), ("b.txt", "b\n")])
    };
    let patch = "[a.txt#{a.txt}]\nPUT 1.=1:\n+A\n[b.txt#{b.txt}]\nPUT 1.=1:\n+B\n";
    let error = run(&files, &EditStore::new(), patch).await.unwrap_err();
    let PatchExecError::Security(SdkError::StaleEpoch(message)) = error else {
        panic!("expected a stale epoch, got {error:?}");
    };
    assert!(message.contains("restore `a.txt` failed"), "{message}");
    assert_eq!(files.text("a.txt").unwrap(), "A\n");
}

#[tokio::test]
async fn a_removed_file_comes_back_with_its_mode() {
    for (patch, fail_write) in [
        (
            "[run.sh#{run.sh}]\nREM\n[b.txt#{b.txt}]\nPUT 1.=1:\n+B\n",
            "b.txt",
        ),
        (
            "[run.sh#{run.sh}]\nREM\n[b.txt#{b.txt}]\nPUT 1.=1:\n+B\nMV run.sh\n",
            "run.sh",
        ),
    ] {
        let files = MemoryFiles {
            fail_write: Some(fail_write.to_owned()),
            ..MemoryFiles::new(&[("b.txt", "b\n")])
        };
        files.put("run.sh", "#!/bin/sh\n", 0o755);
        let error = apply(&files, &EditStore::new(), patch).await.unwrap_err();
        assert!(error.contains("no space left"), "{error}");
        assert_eq!(files.mode("run.sh"), Some(0o755), "{patch}");
        assert_eq!(files.text("run.sh").unwrap(), "#!/bin/sh\n");
        assert_eq!(files.paths(), ["b.txt", "run.sh"]);
    }
}

#[tokio::test]
async fn a_path_is_free_before_another_file_needs_it() {
    let files = MemoryFiles::new(&[("a", "a\n"), ("b", "b\n"), ("c", "c\n"), ("d", "d\n")]);
    apply(
        &files,
        &EditStore::new(),
        "[b#{b}]\nMV a/b\n[a#{a}]\nREM\n[d#{d}]\nMV c/d\n[c#{c}]\nMV c/c\n",
    )
    .await
    .unwrap();
    assert_eq!(files.paths(), ["a/b", "c/c", "c/d"]);
    assert_eq!(files.text("c/c").unwrap(), "c\n");
}

#[tokio::test]
async fn swapped_files_keep_their_snapshots() {
    let files = MemoryFiles::new(&[("x", "x\n"), ("y", "y\n")]);
    let store = EditStore::new();
    apply(&files, &store, "[x#{x}]\nMV y\n[y#{y}]\nMV x\n")
        .await
        .unwrap();
    assert!(store.by_hash("x", &file_hash("y\n")).is_some());
    assert!(store.by_hash("y", &file_hash("x\n")).is_some());
}

#[tokio::test]
async fn seen_lines_move_with_the_edit() {
    let source = numbered_lines(100);
    let files = MemoryFiles::new(&[("a.txt", &source)]);
    let store = EditStore::new();
    let seen: Vec<u32> = (50..=60).collect();
    store.record_read("a.txt", &source, Some(&seen));

    let rows = "+new\n".repeat(20);
    apply(
        &files,
        &store,
        &format!("[a.txt#{{a.txt}}]\nPUT <1:\n{rows}"),
    )
    .await
    .unwrap();

    // Line 55 is `line 35` now, which was never shown. Line 75 is `line 55`.
    let error = apply(&files, &store, "[a.txt#{a.txt}]\nCUT 55.=55\n")
        .await
        .unwrap_err();
    assert!(error.starts_with("UnseenLines"), "{error}");
    apply(&files, &store, "[a.txt#{a.txt}]\nCUT 75.=75\n")
        .await
        .unwrap();
    assert!(!files.text("a.txt").unwrap().contains("line 55\n"));
}

#[tokio::test]
async fn the_reported_tag_is_that_of_the_next_read() {
    for (path, source, body) in [
        ("bom.txt", "a\nb\n", "PUT <1:\n+\u{FEFF}first"),
        ("cr.txt", "a\nb\n", "PUT 1.=1:\n+left\rright"),
        ("crlf.txt", "\u{FEFF}a\r\nb\r\n", "PUT >$:\n+c"),
        ("open.txt", "a\r\nb", "PUT >$:\n+c"),
        ("empty.txt", "", "PUT <1:\n+a"),
        ("all.txt", "a\n", "CUT 1.=1"),
    ] {
        let files = MemoryFiles::new(&[(path, source)]);
        let patch = format!("[{path}#{{{path}}}]\n{body}\n");
        let summary = apply(&files, &EditStore::new(), &patch).await.unwrap();
        let tag = tag_of_next_read(&files.text(path).unwrap());
        assert!(summary.contains(&format!("[{path}#{tag}]")), "{summary}");
    }
}

#[tokio::test]
async fn an_empty_line_after_a_lone_carriage_return_survives() {
    let files = MemoryFiles::new(&[("a.txt", "x\ny\rz\n")]);
    apply(&files, &EditStore::new(), "[a.txt#{a.txt}]\nPUT >2:\n+\n")
        .await
        .unwrap();
    let text = files.text("a.txt").unwrap();
    assert_eq!(text_of_next_read(&text), "x\ny\n\nz\n");
}

#[tokio::test]
async fn registers_and_pastes_have_a_limit() {
    let big = "x".repeat(1024 * 1024 - 1) + "\n";
    let files = MemoryFiles::new(&[("big.txt", &big.repeat(3)), ("small.txt", "s\n")]);
    let store = EditStore::new();

    let pastes = "PUT >$ @big\n".repeat(200);
    let patch =
        format!("[big.txt#{{big.txt}}]\nCUT 1.=3 @big\n[small.txt#{{small.txt}}]\n{pastes}");
    let error = apply(&files, &store, &patch).await.unwrap_err();
    assert!(error.contains("Split it into smaller patches"), "{error}");

    let cuts = (0..65)
        .map(|n| format!("[f{n}#{}]\nCUT 1.=1 @r{n}\n", file_hash("line\n")))
        .collect::<Vec<_>>()
        .concat();
    for n in 0..65 {
        files.put(&format!("f{n}"), "line\n", DEFAULT_MODE);
    }
    let error = apply(&files, &store, &cuts).await.unwrap_err();
    assert!(error.contains("65 registers"), "{error}");
    assert_eq!(files.text("f0").unwrap(), "line\n");
    assert!(store.start_clipboard_batch().named.is_empty());
}

#[tokio::test]
async fn the_summary_of_a_large_change_is_short_and_says_so() {
    let source = numbered_lines(100_000);
    let files = MemoryFiles::new(&[("a.txt", &source)]);
    let store = EditStore::new();
    let summary = apply(&files, &store, "[a.txt#{a.txt}]\nCUT 2.=99999\n")
        .await
        .unwrap();
    assert!(summary.len() < 200 * 1024, "{}", summary.len());
    assert!(summary.contains("more line(s) of this diff are not shown"));
    assert_eq!(files.text("a.txt").unwrap(), "line 1\nline 100000\n");

    // The numbers of empty lines take space too.
    let rows = "+\n".repeat(50_000);
    let summary = apply(&files, &store, &format!("[empty.txt#NEW]\nPUT <1:\n{rows}"))
        .await
        .unwrap();
    assert!(summary.len() < 200 * 1024, "{}", summary.len());

    // Lines that the summary left out were not seen.
    let long = "y".repeat(100 * 1024);
    let files = MemoryFiles::new(&[("long.txt", &format!("a\n{long}\nb\n"))]);
    let seen = store.record_read("long.txt", &files.text("long.txt").unwrap(), Some(&[1]));
    apply(
        &files,
        &store,
        &format!("[long.txt#{seen}]\nPUT 1.=1:\n+A\n"),
    )
    .await
    .unwrap();
    let error = apply(&files, &store, "[long.txt#{long.txt}]\nCUT 2.=2\n")
        .await
        .unwrap_err();
    assert!(error.starts_with("UnseenLines"), "{error}");
    assert!(error.len() < 1024, "{}", error.len());
}

/// A host whose first read makes the user cancel the call.
struct CancellingHost {
    cancel: tokio::sync::watch::Sender<bool>,
    writes: Mutex<BTreeSet<String>>,
}

#[async_trait]
impl HostCapProxy for CancellingHost {
    async fn fs_read(&self, _req: HostFsReadRequest) -> Result<HostFsReadResponse, SdkError> {
        self.cancel.send_replace(true);
        Ok(HostFsReadResponse {
            content: b"a\n".to_vec(),
            eof: true,
            total_size: 2,
        })
    }

    async fn fs_list(&self, _req: HostFsListRequest) -> Result<HostFsListResponse, SdkError> {
        Err(SdkError::CapabilityDenied("not used".to_owned()))
    }

    async fn fs_write(&self, req: HostFsWriteRequest) -> Result<HostFsWriteResponse, SdkError> {
        let path = req.relative_path.as_str().to_owned();
        self.writes.lock().unwrap().insert(path);
        Ok(HostFsWriteResponse { bytes_written: 0 })
    }
}

#[tokio::test]
async fn a_call_that_is_cancelled_while_it_reads_writes_nothing() {
    let (cancel, signal) = CancelSignal::channel();
    let host = Arc::new(CancellingHost {
        cancel,
        writes: Mutex::default(),
    });
    let invocation = ToolInvocation {
        logical_call_id: LogicalCallId::new(1),
        tool_id: "edit".to_owned(),
        arguments_json: json!({
            "patch": format!("[a.txt#{}]\nPUT 1.=1:\n+A\n", file_hash("a\n")),
        }),
        session_id: SessionId::initial(),
        branch_id: BranchId::initial(),
        turn_id: TurnId::initial(),
        binding: None,
        granted_capabilities: Vec::new(),
    };
    let ctx = ToolExecutionContext {
        host_caps: host.clone(),
        progress: ProgressReporter::noop(LogicalCallId::new(1)),
        cancel: signal,
        earlier_settled: EarlierSettled::default(),
    };
    let error = HashlineEditTool::new()
        .execute(invocation, ctx)
        .await
        .unwrap_err();
    assert!(matches!(error, SdkError::Cancelled(_)), "{error}");
    assert!(host.writes.lock().unwrap().is_empty());
}

#[tokio::test]
async fn content_that_is_not_utf8_is_refused() {
    let files = MemoryFiles::default();
    files
        .files
        .lock()
        .unwrap()
        .insert("a.bin".to_owned(), (vec![b'a', 0xff], DEFAULT_MODE));
    let error = apply_patch_transactional("[a.bin#0000]\nREM\n", &files, &EditStore::new())
        .await
        .unwrap_err();
    let PatchExecError::Edit(error) = error else {
        panic!("expected an edit error, got {error:?}");
    };
    assert_eq!(error.kind, Rejection::InvalidInput);
    assert!(error.message.contains("from index 1"), "{}", error.message);
}

/// Contents and the tag and lines they are read as. The tests of `oms-tool-files` and
/// `oms-tool-edit` have the same table, because `read_file` gives out the tags that `edit` checks
/// and the two crates cannot share code.
const TAGGED_CONTENTS: [(&str, &str, &[&str]); 12] = [
    ("", "5D05", &[]),
    ("a", "7456", &["a"]),
    ("a\n", "9585", &["a"]),
    ("a\n\n", "4F66", &["a", ""]),
    ("a\r\nb\r\n", "9A46", &["a", "b"]),
    ("\u{FEFF}a\r\nb", "6540", &["a", "b"]),
    ("\u{FEFF}\u{FEFF}a\n", "6132", &["\u{FEFF}a"]),
    ("a \t\r\nb  \n", "9A46", &["a \t", "b  "]),
    ("a\rb\r\r\nc", "214A", &["a", "b", "", "c"]),
    ("\r\n", "D352", &[""]),
    ("ä€𝄞\u{2028}x\n", "8888", &["ä€𝄞\u{2028}x"]),
    (
        "0123456789abcdef  \n0123456789abcdef\t0123456789abcdef\n",
        "4623",
        &["0123456789abcdef  ", "0123456789abcdef\t0123456789abcdef"],
    ),
];

#[tokio::test]
async fn tags_and_lines_are_those_of_the_read_tool() {
    for (content, tag, lines) in TAGGED_CONTENTS {
        let files = MemoryFiles::new(&[("a.txt", content)]);
        let store = EditStore::new();
        // A wrong tag makes the tool show the file as it numbers it.
        let last = lines.len().max(1);
        let probe = format!("[a.txt#XXXX]\nCUT 1.={last}\n");
        let probe = probe.replace("XXXX", if tag == "0000" { "0001" } else { "0000" });
        let error = apply(&files, &store, &probe).await.unwrap_err();
        assert!(
            error.contains(&format!("[a.txt#{tag}]")),
            "{content:?}: {error}"
        );
        for (index, line) in lines.iter().enumerate() {
            let shown = format!("{}:{line}", index + 1);
            assert!(error.contains(&shown), "{content:?}: {error}");
        }

        // The tag is accepted, and the file has exactly these lines.
        let behind = format!("[a.txt#{tag}]\nPUT >{}:\n+x\n", lines.len() + 1);
        let error = apply(&files, &store, &behind).await.unwrap_err();
        let count = format!("(file has {} lines)", lines.len());
        assert!(error.contains(&count), "{content:?}: {error}");
    }
}

#[tokio::test]
async fn block_edits_require_all_resolved_lines_to_be_seen() {
    let source = "fn secret() {\n    let a = 1;\n    let b = 2;\n    a + b\n}\n";

    // Replacing, cutting, or pasting over a multi-line block when only line 1 was seen must fail.
    for patch in [
        "[lib.rs#{lib.rs}]\nPUT 1*:\n+fn secret() {}\n",
        "[lib.rs#{lib.rs}]\nCUT 1*\n",
        "[lib.rs#{lib.rs}]\nCUT 1* @leaked\n",
        "[src.txt#{src.txt}]\nCUT 1.=1 @saved\n[lib.rs#{lib.rs}]\nPUT 1* @saved\n",
        "[lib.rs#{lib.rs}]\nPUT >1*:\n+fn after() {}\n",
    ] {
        let files = MemoryFiles::new(&[("lib.rs", source), ("src.txt", "replacement\n")]);
        let store = EditStore::new();
        store.record_read("lib.rs", source, Some(&[1]));
        store.record_read("src.txt", "replacement\n", None);

        let error = apply(&files, &store, patch).await.unwrap_err();
        assert!(error.starts_with("UnseenLines"), "{patch}: {error}");
        assert_eq!(files.text("lib.rs").unwrap(), source);
        assert!(store.start_clipboard_batch().named.is_empty());
    }

    // Inserting after a block when only the closing line was seen (opener unseen) must also fail.
    let files = MemoryFiles::new(&[("lib.rs", source)]);
    let store = EditStore::new();
    store.record_read("lib.rs", source, Some(&[5]));
    let error = apply(
        &files,
        &store,
        "[lib.rs#{lib.rs}]\nPUT >1*:\n+fn after() {}\n",
    )
    .await
    .unwrap_err();
    assert!(error.starts_with("UnseenLines"), "{error}");
    assert_eq!(files.text("lib.rs").unwrap(), source);

    // Once the rejection reveals the remaining lines of the block, retrying succeeds.
    let files = MemoryFiles::new(&[("lib.rs", source)]);
    let store = EditStore::new();
    store.record_read("lib.rs", source, Some(&[1]));
    let patch = "[lib.rs#{lib.rs}]\nPUT 1*:\n+fn secret() {}\n";
    let error = apply(&files, &store, patch).await.unwrap_err();
    assert!(error.starts_with("UnseenLines"), "{error}");
    assert_eq!(files.text("lib.rs").unwrap(), source);

    apply(&files, &store, patch).await.unwrap();
    assert_eq!(files.text("lib.rs").unwrap(), "fn secret() {}\n");

    // A block larger than the reveal cap still refuses a blind retry until every line is seen.
    let body = (1..=50)
        .map(|idx| format!("    let v{idx} = {idx};\n"))
        .collect::<Vec<_>>()
        .concat();
    let long_block = format!("fn huge() {{\n{body}}}\n");
    let files = MemoryFiles::new(&[("huge.rs", &long_block)]);
    let store = EditStore::new();
    store.record_read("huge.rs", &long_block, Some(&[1]));
    let cut_patch = "[huge.rs#{huge.rs}]\nCUT 1*\n";

    let first_err = apply(&files, &store, cut_patch).await.unwrap_err();
    assert!(first_err.starts_with("UnseenLines"), "{first_err}");
    let second_err = apply(&files, &store, cut_patch).await.unwrap_err();
    assert!(second_err.starts_with("UnseenLines"), "{second_err}");
    assert_eq!(files.text("huge.rs").unwrap(), long_block);

    apply(&files, &store, cut_patch).await.unwrap();
    assert_eq!(files.text("huge.rs").unwrap(), "");
}

#[tokio::test]
async fn header_only_probe_does_not_bypass_seen_lines_provenance() {
    let source = "alpha\nbeta\ngamma\ndelta\nepsilon\n";
    let files = MemoryFiles::new(&[("target.rs", source)]);
    let store = EditStore::new();

    // Probing an unread file with a header-only section returns its live tag without displaying lines.
    let probe_err = apply(&files, &store, "[target.rs#0000]\n")
        .await
        .unwrap_err();
    assert!(probe_err.starts_with("HeaderOnly"), "{probe_err}");
    let actual_tag = file_hash(source);
    assert!(
        probe_err.contains(&format!("[target.rs#{actual_tag}]")),
        "{probe_err}"
    );

    // Using that tag to blindly edit an unseen line must be refused with UnseenLines.
    let edit_line_3 = format!("[target.rs#{actual_tag}]\nPUT 3.=3:\n+GAMMA\n");
    let error = apply(&files, &store, &edit_line_3).await.unwrap_err();
    assert!(error.starts_with("UnseenLines"), "{error}");
    assert_eq!(files.text("target.rs").unwrap(), source);

    // Lines outside the revealed context window remain unseen, while revealed line 3 can be edited.
    let edit_line_5 = format!("[target.rs#{actual_tag}]\nPUT 5.=5:\n+EPSILON\n");
    let still_unseen = apply(&files, &store, &edit_line_5).await.unwrap_err();
    assert!(still_unseen.starts_with("UnseenLines"), "{still_unseen}");

    apply(&files, &store, &edit_line_3).await.unwrap();
    assert_eq!(
        files.text("target.rs").unwrap(),
        "alpha\nbeta\nGAMMA\ndelta\nepsilon\n"
    );

    // Probing a partially read file preserves its previously seen lines without exposing unseen ones.
    let files = MemoryFiles::new(&[("partial.rs", source)]);
    let store = EditStore::new();
    store.record_read("partial.rs", source, Some(&[1]));
    let probe_err = apply(&files, &store, "[partial.rs#0000]\n")
        .await
        .unwrap_err();
    assert!(probe_err.starts_with("HeaderOnly"), "{probe_err}");

    let unseen_err = apply(
        &files,
        &store,
        &format!("[partial.rs#{actual_tag}]\nPUT 5.=5:\n+EPSILON\n"),
    )
    .await
    .unwrap_err();
    assert!(unseen_err.starts_with("UnseenLines"), "{unseen_err}");

    apply(
        &files,
        &store,
        &format!("[partial.rs#{actual_tag}]\nPUT 1.=1:\n+ALPHA\n"),
    )
    .await
    .unwrap();
    assert_eq!(
        files.text("partial.rs").unwrap(),
        "ALPHA\nbeta\ngamma\ndelta\nepsilon\n"
    );
}

static TEMP_WORKSPACE_SEQ: AtomicU64 = AtomicU64::new(1);

struct TempDirWorkspace {
    dir: PathBuf,
}

impl TempDirWorkspace {
    fn new(label: &str) -> Self {
        let seq = TEMP_WORKSPACE_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "oms-tool-edit-safety-{label}-{}-{seq}",
            std::process::id(),
        ));
        #[expect(
            clippy::let_underscore_must_use,
            reason = "best-effort cleanup of stale test directory"
        )]
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Self { dir }
    }

    fn path(&self, rel: &str) -> PathBuf {
        self.dir.join(rel)
    }

    fn root_entries(&self) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(&self.dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }
}

impl Drop for TempDirWorkspace {
    fn drop(&mut self) {
        #[expect(
            clippy::let_underscore_must_use,
            reason = "best-effort temp workspace cleanup in Drop"
        )]
        let _ = fs::remove_dir_all(&self.dir);
    }
}

/// Real-filesystem [`FileBackend`] over a temporary directory with injectable commit failures.
struct RealDirBackend {
    root: PathBuf,
    fail_write: Option<String>,
    fail_rename: Option<String>,
    fail_remove: Option<String>,
    fail_remove_parked: bool,
    fail_remove_empty_dir: Option<String>,
}

impl RealDirBackend {
    fn new(root: &Path) -> Self {
        Self {
            root: root.to_path_buf(),
            fail_write: None,
            fail_rename: None,
            fail_remove: None,
            fail_remove_parked: false,
            fail_remove_empty_dir: None,
        }
    }

    fn resolve(&self, path: &RelativeResourcePath) -> PathBuf {
        self.root.join(path.as_str())
    }
}

fn map_io_error(path: &str, err: &std::io::Error) -> BackendError {
    match err.kind() {
        ErrorKind::NotFound => BackendError::NotFound(format!("{path}: {err}")),
        ErrorKind::AlreadyExists => BackendError::AlreadyExists(format!("{path}: {err}")),
        _ => BackendError::Io(format!("{path}: {err}")),
    }
}

#[async_trait]
impl FileBackend for RealDirBackend {
    async fn read_file(&self, path: &RelativeResourcePath) -> Result<Vec<u8>, BackendError> {
        let full = self.resolve(path);
        fs::read(&full).map_err(|err| map_io_error(path.as_str(), &err))
    }

    async fn write_file(
        &self,
        path: &RelativeResourcePath,
        content: Vec<u8>,
        create_parents: bool,
        overwrite: bool,
    ) -> Result<(), BackendError> {
        if self.fail_write.as_deref() == Some(path.as_str()) {
            return Err(BackendError::Io(format!(
                "{}: simulated ENOSPC",
                path.as_str()
            )));
        }
        let full = self.resolve(path);
        if create_parents {
            if let Some(parent) = full.parent() {
                fs::create_dir_all(parent).map_err(|err| map_io_error(path.as_str(), &err))?;
            }
        }
        if !overwrite && full.exists() {
            return Err(BackendError::AlreadyExists(path.as_str().to_owned()));
        }
        fs::write(&full, content).map_err(|err| map_io_error(path.as_str(), &err))
    }

    async fn remove_file(&self, path: &RelativeResourcePath) -> Result<(), BackendError> {
        if self.fail_remove.as_deref() == Some(path.as_str())
            || (self.fail_remove_parked && path.as_str().contains(".hashline-swap-"))
        {
            return Err(BackendError::Io(format!(
                "{}: simulated unlink failure",
                path.as_str()
            )));
        }
        let full = self.resolve(path);
        fs::remove_file(&full).map_err(|err| map_io_error(path.as_str(), &err))
    }

    async fn rename_file(
        &self,
        from: &RelativeResourcePath,
        to: &RelativeResourcePath,
        create_parents: bool,
        overwrite: bool,
    ) -> Result<(), BackendError> {
        if self.fail_rename.as_deref() == Some(to.as_str()) {
            return Err(BackendError::Io(format!(
                "{}: simulated rename failure",
                to.as_str()
            )));
        }
        let src = self.resolve(from);
        let dst = self.resolve(to);
        if create_parents {
            if let Some(parent) = dst.parent() {
                fs::create_dir_all(parent).map_err(|err| map_io_error(to.as_str(), &err))?;
            }
        }
        if dst.is_dir() {
            return Err(BackendError::Io(format!("{}: is a directory", to.as_str())));
        }
        if !overwrite && dst.exists() {
            return Err(BackendError::AlreadyExists(to.as_str().to_owned()));
        }
        fs::rename(&src, &dst).map_err(|err| map_io_error(to.as_str(), &err))
    }

    fn supports_remove_empty_dir(&self) -> bool {
        true
    }

    async fn remove_empty_dir(&self, path: &RelativeResourcePath) -> Result<(), BackendError> {
        if self.fail_remove_empty_dir.as_deref() == Some(path.as_str()) {
            return Err(BackendError::Io(format!(
                "{}: simulated rmdir failure",
                path.as_str()
            )));
        }
        let full = self.resolve(path);
        fs::remove_dir(&full).map_err(|err| map_io_error(path.as_str(), &err))
    }
}

/// Wraps a real [`ConfinedFsCapBroker`] and saves new bytes to a watched path right after its
/// first read, simulating a concurrent external edit between staging and commit.
struct ConcurrentEditBroker {
    inner: Arc<ConfinedFsCapBroker>,
    root_dir: PathBuf,
    mutate_after_first_read: Mutex<Option<(String, Vec<u8>)>>,
}

#[async_trait]
impl HostCapProxy for ConcurrentEditBroker {
    async fn fs_read(&self, req: HostFsReadRequest) -> Result<HostFsReadResponse, SdkError> {
        let rel = req.relative_path.as_str().to_owned();
        let resp = self.inner.fs_read(req).await?;
        let mut pending = self.mutate_after_first_read.lock().unwrap();
        if pending.as_ref().is_some_and(|(target, _)| *target == rel) {
            if let Some((_, bytes)) = pending.take() {
                fs::write(self.root_dir.join(&rel), bytes).unwrap();
            }
        }
        Ok(resp)
    }

    async fn fs_list(&self, req: HostFsListRequest) -> Result<HostFsListResponse, SdkError> {
        self.inner.fs_list(req).await
    }

    async fn fs_write(&self, req: HostFsWriteRequest) -> Result<HostFsWriteResponse, SdkError> {
        self.inner.fs_write(req).await
    }

    async fn fs_remove(&self, req: HostFsRemoveRequest) -> Result<(), SdkError> {
        self.inner.fs_remove(req).await
    }

    async fn fs_rename(&self, req: HostFsRenameRequest) -> Result<(), SdkError> {
        self.inner.fs_rename(req).await
    }
}

fn edit_invocation(patch: &str) -> ToolInvocation {
    ToolInvocation {
        logical_call_id: LogicalCallId::new(1),
        tool_id: "edit".to_owned(),
        arguments_json: json!({ "patch": patch }),
        session_id: SessionId::initial(),
        branch_id: BranchId::initial(),
        turn_id: TurnId::initial(),
        binding: None,
        granted_capabilities: Vec::new(),
    }
}

fn edit_ctx(host_caps: Arc<dyn HostCapProxy>) -> ToolExecutionContext {
    ToolExecutionContext {
        host_caps,
        progress: ProgressReporter::noop(LogicalCallId::new(1)),
        cancel: CancelSignal::never(),
        earlier_settled: EarlierSettled::default(),
    }
}

#[tokio::test]
async fn file_to_directory_staging_and_commit_succeed_on_real_filesystem() {
    let ws = TempDirWorkspace::new("file-to-dir-ok");
    for (name, body) in [
        ("a", "a\n"),
        ("b", "b\n"),
        ("c", "c\n"),
        ("d", "d\n"),
        ("e", "e\n"),
    ] {
        fs::write(ws.path(name), body).unwrap();
    }
    #[cfg(unix)]
    fs::set_permissions(ws.path("c"), PermissionsExt::from_mode(0o755)).unwrap();

    let backend = RealDirBackend::new(&ws.dir);
    let patch = format!(
        "\
[b#{}]
MV a/b
[a#{}]
REM
[d#{}]
MV c/d
[c#{}]
PUT 1.=1:
+edited-c
MV c/c
[e/sub/new.txt#NEW]
PUT <1:
+fresh
[e#{}]
REM
",
        file_hash("b\n"),
        file_hash("a\n"),
        file_hash("d\n"),
        file_hash("c\n"),
        file_hash("e\n"),
    );

    apply_patch_transactional(&patch, &backend, &EditStore::new())
        .await
        .expect("real-filesystem backend with empty-dir removal must commit file-to-dir patch");

    assert_eq!(fs::read_to_string(ws.path("a/b")).unwrap(), "b\n");
    assert_eq!(fs::read_to_string(ws.path("c/c")).unwrap(), "edited-c\n");
    #[cfg(unix)]
    assert_eq!(
        fs::symlink_metadata(ws.path("c/c"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o755
    );
    assert_eq!(fs::read_to_string(ws.path("c/d")).unwrap(), "d\n");
    assert_eq!(
        fs::read_to_string(ws.path("e/sub/new.txt")).unwrap(),
        "fresh\n"
    );
    assert_eq!(ws.root_entries(), ["a", "c", "e"]);
}

#[tokio::test]
async fn file_to_directory_patches_are_refused_without_mutation_over_broker() {
    let ws = TempDirWorkspace::new("file-to-dir-broker-refuse");
    fs::write(ws.path("a"), "precious original\n").unwrap();
    fs::write(ws.path("b"), "sibling\n").unwrap();
    fs::write(ws.path("later.txt"), "later\n").unwrap();
    #[cfg(unix)]
    fs::set_permissions(ws.path("a"), PermissionsExt::from_mode(0o755)).unwrap();

    let broker = Arc::new(ConfinedFsCapBroker::new(LiveEpochFence::initial()));
    broker.register_root(
        BrokeredRoot::open_default(ResourceHandleId::new("workspace").unwrap(), &ws.dir)
            .unwrap()
            .with_write_enabled(64),
    );
    let tool = HashlineEditTool::new();
    let tag_a = file_hash("precious original\n");
    let tag_b = file_hash("sibling\n");
    let tag_later = file_hash("later\n");

    // Every single-patch file-to-directory transition over BrokerFileBackend (which cannot
    // remove created directories on rollback) must be refused BEFORE mutating disk:
    // 1. Nested reserved metadata failure after a sibling `#NEW` under `a/`.
    // 2. `PUT` + `MV a -> a/a` with a nested reserved metadata failure (would lose original bytes
    //    if pre-overwritten and left behind an unremovable `a/` directory).
    // 3. Broker `max_write_bytes` cap failure after a first `#NEW` under `a/`.
    // 4. File-to-dir patch mixed with a normal edit to `later.txt`.
    // 5. Minimal single file-to-dir transition (`REM a` + `a/b#NEW`).
    let oversized = "x".repeat(128);
    let refused_patches = [
        format!(
            "[a#{tag_a}]\nREM\n[a/b#NEW]\nPUT <1:\n+b\n[a/.git/hooks/pre-commit#NEW]\nPUT <1:\n+#!/bin/sh\n"
        ),
        format!("[a#{tag_a}]\nPUT 1.=1:\n+edited\nMV a/a\n[a/.git/evil#NEW]\nPUT <1:\n+evil\n"),
        format!("[a#{tag_a}]\nREM\n[a/b#NEW]\nPUT <1:\n+b\n[a/huge#NEW]\nPUT <1:\n+{oversized}\n"),
        format!(
            "[a#{tag_a}]\nREM\n[a/b#NEW]\nPUT <1:\n+b\n[later.txt#{tag_later}]\nPUT 1.=1:\n+modified\n"
        ),
        format!("[a#{tag_a}]\nMV other\n[b#{tag_b}]\nMV a/b\n"),
        format!("[a#{tag_a}]\nREM\n[a/b#NEW]\nPUT <1:\n+b\n"),
    ];

    for patch in refused_patches {
        let out = tool
            .execute(edit_invocation(&patch), edit_ctx(broker.clone()))
            .await
            .expect("refusal must return semantic ToolOutput without security error");
        assert!(out.is_error, "file-to-dir patch must be refused: {patch}");
        assert_eq!(out.details_json["error_kind"], "Apply", "{out:?}");
        let err_msg = out.details_json["error"].as_str().unwrap_or("");
        assert!(
            err_msg.contains("two patches"),
            "error must guide caller to split into two patches: {err_msg}"
        );
        assert!(
            !err_msg.contains("rollback encountered"),
            "refusal must occur before any disk mutation: {err_msg}"
        );
        assert!(ws.path("a").is_file(), "`a` must remain a regular file");
        assert_eq!(
            fs::read_to_string(ws.path("a")).unwrap(),
            "precious original\n"
        );
        #[cfg(unix)]
        assert_eq!(
            fs::symlink_metadata(ws.path("a"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o755
        );
        assert_eq!(fs::read_to_string(ws.path("later.txt")).unwrap(), "later\n");
        assert_eq!(ws.root_entries(), ["a", "b", "later.txt"]);
    }

    // Exact-path replacement (no directory created) still executes and rolls back cleanly over
    // the broker on concurrent edits or reserved-path failures.
    let concurrent = Arc::new(ConcurrentEditBroker {
        inner: broker.clone(),
        root_dir: ws.dir.clone(),
        mutate_after_first_read: Mutex::new(Some((
            "later.txt".to_owned(),
            b"externally modified\n".to_vec(),
        ))),
    });
    let exact_replace_concurrent = format!(
        "[a#{tag_a}]\nREM\n[b#{tag_b}]\nMV a\n[later.txt#{tag_later}]\nPUT 1.=1:\n+modified\n"
    );
    let out = tool
        .execute(
            edit_invocation(&exact_replace_concurrent),
            edit_ctx(concurrent),
        )
        .await
        .expect("semantic TagMismatch returns ToolOutput");
    assert!(out.is_error);
    assert_eq!(out.details_json["error_kind"], "TagMismatch");
    assert!(
        !out.details_json["error"]
            .as_str()
            .unwrap_or("")
            .contains("rollback encountered")
    );
    assert_eq!(
        fs::read_to_string(ws.path("a")).unwrap(),
        "precious original\n"
    );
    #[cfg(unix)]
    assert_eq!(
        fs::symlink_metadata(ws.path("a"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o755
    );
    assert_eq!(fs::read_to_string(ws.path("b")).unwrap(), "sibling\n");
    assert_eq!(
        fs::read_to_string(ws.path("later.txt")).unwrap(),
        "externally modified\n"
    );
    assert_eq!(ws.root_entries(), ["a", "b", "later.txt"]);

    // Exact-path replacement followed by a hard `CapabilityDenied` after `a` was already parked
    // and `b` was already moved into `a` rolls back cleanly over the broker.
    let exact_replace_denied = format!(
        "[a#{tag_a}]\nREM\n[b#{tag_b}]\nMV a\n[.git/hooks/pre-commit#NEW]\nPUT <1:\n+#!/bin/sh\n"
    );
    let deny_err = tool
        .execute(
            edit_invocation(&exact_replace_denied),
            edit_ctx(broker.clone()),
        )
        .await
        .unwrap_err();
    let SdkError::CapabilityDenied(deny_msg) = deny_err else {
        panic!("expected CapabilityDenied, got {deny_err:?}");
    };
    assert!(
        !deny_msg.contains("rollback encountered"),
        "exact-path rollback over broker must succeed cleanly: {deny_msg}"
    );
    assert_eq!(
        fs::read_to_string(ws.path("a")).unwrap(),
        "precious original\n"
    );
    #[cfg(unix)]
    assert_eq!(
        fs::symlink_metadata(ws.path("a"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o755
    );
    assert_eq!(fs::read_to_string(ws.path("b")).unwrap(), "sibling\n");
    assert_eq!(ws.root_entries(), ["a", "b", "later.txt"]);

    // Sibling prefix (`a2/b` while removing `a`) is NOT a file-to-directory transition and must
    // still succeed in one patch over the broker, and then the two-patch workflow (`a/b#NEW`)
    // succeeds cleanly too.
    let step_one = format!("[a#{tag_a}]\nREM\n[a2/b#NEW]\nPUT <1:\n+sibling-dir\n");
    let out_one = tool
        .execute(edit_invocation(&step_one), edit_ctx(broker.clone()))
        .await
        .expect("step 1 must succeed");
    assert!(!out_one.is_error, "step 1 failed: {out_one:?}");
    assert_eq!(
        fs::read_to_string(ws.path("a2/b")).unwrap(),
        "sibling-dir\n"
    );
    let step_two = "[a/b#NEW]\nPUT <1:\n+b\n";
    let out_two = tool
        .execute(edit_invocation(step_two), edit_ctx(broker))
        .await
        .expect("step 2 must succeed");
    assert!(!out_two.is_error, "step 2 failed: {out_two:?}");
    assert_eq!(fs::read_to_string(ws.path("a/b")).unwrap(), "b\n");
}

#[tokio::test]
async fn default_file_backend_rejects_empty_dir_removal_explicitly() {
    struct MinimalBackend {
        writes: Mutex<Vec<String>>,
    }

    #[async_trait]
    impl FileBackend for MinimalBackend {
        async fn read_file(&self, path: &RelativeResourcePath) -> Result<Vec<u8>, BackendError> {
            if path.as_str() == "a" {
                Ok(b"original\n".to_vec())
            } else {
                Err(BackendError::NotFound(path.as_str().to_owned()))
            }
        }

        async fn write_file(
            &self,
            path: &RelativeResourcePath,
            _content: Vec<u8>,
            _create_parents: bool,
            _overwrite: bool,
        ) -> Result<(), BackendError> {
            self.writes.lock().unwrap().push(path.as_str().to_owned());
            Ok(())
        }

        async fn remove_file(&self, path: &RelativeResourcePath) -> Result<(), BackendError> {
            self.writes.lock().unwrap().push(path.as_str().to_owned());
            Ok(())
        }

        async fn rename_file(
            &self,
            _from: &RelativeResourcePath,
            to: &RelativeResourcePath,
            _create_parents: bool,
            _overwrite: bool,
        ) -> Result<(), BackendError> {
            self.writes.lock().unwrap().push(to.as_str().to_owned());
            Ok(())
        }
    }

    let backend = MinimalBackend {
        writes: Mutex::new(Vec::new()),
    };
    assert!(!backend.supports_remove_empty_dir());
    let dir_path = RelativeResourcePath::parse("a").unwrap();
    let rmdir_err = backend
        .remove_empty_dir(&dir_path)
        .await
        .expect_err("default remove_empty_dir must fail explicitly instead of returning Ok(())");
    assert!(
        matches!(rmdir_err, BackendError::Io(ref msg) if msg.contains("does not support")),
        "unexpected default remove_empty_dir error: {rmdir_err:?}"
    );

    let patch = format!(
        "[a#{}]\nREM\n[a/b#NEW]\nPUT <1:\n+b\n",
        file_hash("original\n")
    );
    let err = apply_patch_transactional(&patch, &backend, &EditStore::new())
        .await
        .unwrap_err();
    let PatchExecError::Edit(edit_err) = err else {
        panic!("expected Apply edit error, got {err:?}");
    };
    assert_eq!(edit_err.kind, Rejection::Apply);
    assert!(
        backend.writes.lock().unwrap().is_empty(),
        "no mutation may run when backend cannot remove empty directories"
    );
}

#[tokio::test]
async fn file_to_directory_rollback_after_directory_creation_restores_original_file() {
    let tag_a = file_hash("original-a\n");
    let tag_x = file_hash("original-x\n");

    // 1. Failure on second nested #NEW file after `a/` and `a/sub/` were already created.
    {
        let ws = TempDirWorkspace::new("dir-rb-new");
        fs::write(ws.path("a"), "original-a\n").unwrap();
        #[cfg(unix)]
        fs::set_permissions(ws.path("a"), PermissionsExt::from_mode(0o755)).unwrap();

        let mut backend = RealDirBackend::new(&ws.dir);
        backend.fail_write = Some("a/sub/c".to_owned());
        let patch =
            format!("[a#{tag_a}]\nREM\n[a/sub/b#NEW]\nPUT <1:\n+b\n[a/sub/c#NEW]\nPUT <1:\n+c\n");
        let err = apply_patch_transactional(&patch, &backend, &EditStore::new())
            .await
            .unwrap_err();
        let PatchExecError::Edit(edit_err) = err else {
            panic!("expected Io edit error, got {err:?}");
        };
        assert!(
            edit_err.message.contains("simulated "),
            "expected commit-time failure, got: {}",
            edit_err.message
        );
        assert!(
            !edit_err.message.contains("rollback encountered"),
            "unexpected rollback failure: {}",
            edit_err.message
        );
        assert!(ws.path("a").is_file());
        assert_eq!(fs::read_to_string(ws.path("a")).unwrap(), "original-a\n");
        #[cfg(unix)]
        assert_eq!(
            fs::symlink_metadata(ws.path("a"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o755
        );
        assert_eq!(ws.root_entries(), ["a"]);
    }

    // 2. Failure on second move into `a/` after `MV a -> a/a` already created `a/`.
    {
        let ws = TempDirWorkspace::new("dir-rb-mv");
        fs::write(ws.path("a"), "original-a\n").unwrap();
        fs::write(ws.path("x"), "original-x\n").unwrap();
        #[cfg(unix)]
        fs::set_permissions(ws.path("a"), PermissionsExt::from_mode(0o755)).unwrap();

        let mut backend = RealDirBackend::new(&ws.dir);
        backend.fail_rename = Some("a/sub/x".to_owned());
        let patch = format!("[a#{tag_a}]\nPUT 1.=1:\n+edited-a\nMV a/a\n[x#{tag_x}]\nMV a/sub/x\n");
        let err = apply_patch_transactional(&patch, &backend, &EditStore::new())
            .await
            .unwrap_err();
        let PatchExecError::Edit(edit_err) = err else {
            panic!("expected Io edit error, got {err:?}");
        };
        assert!(
            edit_err.message.contains("simulated "),
            "expected commit-time failure, got: {}",
            edit_err.message
        );
        assert!(
            !edit_err.message.contains("rollback encountered"),
            "unexpected rollback failure: {}",
            edit_err.message
        );
        assert!(ws.path("a").is_file());
        assert_eq!(fs::read_to_string(ws.path("a")).unwrap(), "original-a\n");
        assert_eq!(fs::read_to_string(ws.path("x")).unwrap(), "original-x\n");
        assert_eq!(ws.root_entries(), ["a", "x"]);
    }

    // 3. Failure when removing parked `a` after `a/b` created directory `a/`.
    {
        let ws = TempDirWorkspace::new("dir-rb-unlink");
        fs::write(ws.path("a"), "original-a\n").unwrap();

        let mut backend = RealDirBackend::new(&ws.dir);
        backend.fail_remove_parked = true;
        let patch = format!("[a#{tag_a}]\nREM\n[a/b#NEW]\nPUT <1:\n+b\n");
        let err = apply_patch_transactional(&patch, &backend, &EditStore::new())
            .await
            .unwrap_err();
        let PatchExecError::Edit(edit_err) = err else {
            panic!("expected Io edit error, got {err:?}");
        };
        assert!(
            edit_err.message.contains("simulated "),
            "expected commit-time failure, got: {}",
            edit_err.message
        );
        assert!(
            !edit_err.message.contains("rollback encountered"),
            "unexpected rollback failure: {}",
            edit_err.message
        );
        assert!(ws.path("a").is_file());
        assert_eq!(fs::read_to_string(ws.path("a")).unwrap(), "original-a\n");
        assert_eq!(ws.root_entries(), ["a"]);
    }

    // 4. `MV a -> other` + `MV x -> a/b` + failing `[a/c#NEW]` rolls back `a/` before restoring `a`.
    {
        let ws = TempDirWorkspace::new("dir-rb-mv-other");
        fs::write(ws.path("a"), "original-a\n").unwrap();
        fs::write(ws.path("x"), "original-x\n").unwrap();

        let mut backend = RealDirBackend::new(&ws.dir);
        backend.fail_write = Some("a/c".to_owned());
        let patch = format!("[a#{tag_a}]\nMV other\n[x#{tag_x}]\nMV a/b\n[a/c#NEW]\nPUT <1:\n+c\n");
        let err = apply_patch_transactional(&patch, &backend, &EditStore::new())
            .await
            .unwrap_err();
        let PatchExecError::Edit(edit_err) = err else {
            panic!("expected Io edit error, got {err:?}");
        };
        assert!(
            edit_err.message.contains("simulated "),
            "expected commit-time failure, got: {}",
            edit_err.message
        );
        assert!(
            !edit_err.message.contains("rollback encountered"),
            "unexpected rollback failure: {}",
            edit_err.message
        );
        assert!(ws.path("a").is_file());
        assert_eq!(fs::read_to_string(ws.path("a")).unwrap(), "original-a\n");
        assert_eq!(fs::read_to_string(ws.path("x")).unwrap(), "original-x\n");
        assert_eq!(ws.root_entries(), ["a", "x"]);
    }

    // 5. Nested file `dir/a` -> `dir/a/sub/b` preserves pre-existing parent `dir/` on rollback.
    {
        let ws = TempDirWorkspace::new("dir-rb-nested-parent");
        fs::create_dir_all(ws.path("dir")).unwrap();
        fs::write(ws.path("dir/a"), "original-a\n").unwrap();

        let mut backend = RealDirBackend::new(&ws.dir);
        backend.fail_write = Some("dir/a/sub/c".to_owned());
        let patch = format!(
            "[dir/a#{tag_a}]\nREM\n[dir/a/sub/b#NEW]\nPUT <1:\n+b\n[dir/a/sub/c#NEW]\nPUT <1:\n+c\n"
        );
        let err = apply_patch_transactional(&patch, &backend, &EditStore::new())
            .await
            .unwrap_err();
        let PatchExecError::Edit(edit_err) = err else {
            panic!("expected Io edit error, got {err:?}");
        };
        assert!(
            edit_err.message.contains("simulated "),
            "expected commit-time failure, got: {}",
            edit_err.message
        );
        assert!(
            !edit_err.message.contains("rollback encountered"),
            "unexpected rollback failure: {}",
            edit_err.message
        );
        assert!(ws.path("dir").is_dir());
        assert!(ws.path("dir/a").is_file());
        assert_eq!(
            fs::read_to_string(ws.path("dir/a")).unwrap(),
            "original-a\n"
        );
        assert_eq!(ws.root_entries(), ["dir"]);
    }

    // 6. Cross-phase move cycle `a -> b` and `b -> a/x` both commits and rolls back cleanly.
    {
        let ws = TempDirWorkspace::new("dir-rb-cycle");
        fs::write(ws.path("a"), "original-a\n").unwrap();
        fs::write(ws.path("b"), "original-x\n").unwrap();

        let mut backend = RealDirBackend::new(&ws.dir);
        backend.fail_write = Some("a/y".to_owned());
        let failing_patch =
            format!("[a#{tag_a}]\nMV b\n[b#{tag_x}]\nMV a/x\n[a/y#NEW]\nPUT <1:\n+y\n");
        let err = apply_patch_transactional(&failing_patch, &backend, &EditStore::new())
            .await
            .unwrap_err();
        let PatchExecError::Edit(edit_err) = err else {
            panic!("expected Io edit error, got {err:?}");
        };
        assert!(
            edit_err.message.contains("simulated "),
            "expected commit-time failure, got: {}",
            edit_err.message
        );
        assert!(
            !edit_err.message.contains("rollback encountered"),
            "unexpected rollback failure: {}",
            edit_err.message
        );
        assert!(ws.path("a").is_file());
        assert!(ws.path("b").is_file());
        assert_eq!(fs::read_to_string(ws.path("a")).unwrap(), "original-a\n");
        assert_eq!(fs::read_to_string(ws.path("b")).unwrap(), "original-x\n");
        assert_eq!(ws.root_entries(), ["a", "b"]);

        backend.fail_write = None;
        let ok_patch = format!("[a#{tag_a}]\nMV b\n[b#{tag_x}]\nMV a/x\n");
        apply_patch_transactional(&ok_patch, &backend, &EditStore::new())
            .await
            .unwrap();
        assert_eq!(fs::read_to_string(ws.path("b")).unwrap(), "original-a\n");
        assert_eq!(fs::read_to_string(ws.path("a/x")).unwrap(), "original-x\n");
        assert_eq!(ws.root_entries(), ["a", "b"]);
    }

    // 7. Phase 3 removal failure AFTER `PUT + MV a -> a/a` was overwritten rolls back cleanly.
    {
        let ws = TempDirWorkspace::new("dir-rb-post-overwrite");
        fs::write(ws.path("a"), "original-a\n").unwrap();
        fs::write(ws.path("d"), "original-x\n").unwrap();
        #[cfg(unix)]
        fs::set_permissions(ws.path("a"), PermissionsExt::from_mode(0o755)).unwrap();

        let mut backend = RealDirBackend::new(&ws.dir);
        backend.fail_remove = Some("d".to_owned());
        let patch = format!("[a#{tag_a}]\nPUT 1.=1:\n+edited-a\nMV a/a\n[d#{tag_x}]\nREM\n");
        let err = apply_patch_transactional(&patch, &backend, &EditStore::new())
            .await
            .unwrap_err();
        let PatchExecError::Edit(edit_err) = err else {
            panic!("expected Io edit error, got {err:?}");
        };
        assert!(
            edit_err.message.contains("simulated unlink failure"),
            "unexpected error: {}",
            edit_err.message
        );
        assert!(
            !edit_err.message.contains("rollback encountered"),
            "unexpected rollback failure: {}",
            edit_err.message
        );
        assert!(ws.path("a").is_file());
        assert_eq!(fs::read_to_string(ws.path("a")).unwrap(), "original-a\n");
        #[cfg(unix)]
        assert_eq!(
            fs::symlink_metadata(ws.path("a"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o755
        );
        assert_eq!(fs::read_to_string(ws.path("d")).unwrap(), "original-x\n");
        assert_eq!(ws.root_entries(), ["a", "d"]);
    }
}

#[tokio::test]
async fn file_to_directory_move_with_edit_preserves_original_bytes_when_rmdir_fails() {
    let tag_a = file_hash("original-a\n");
    let tag_d = file_hash("original-d\n");

    // Case A: Failure during Phase 2 `#NEW` write before moved-file overwrite, combined with a
    // failing `remove_empty_dir`: rollback surfaces the rmdir error explicitly and the parked file
    // still holds the exact original bytes (never uncommitted edited bytes).
    {
        let ws = TempDirWorkspace::new("dir-rb-rmdir-fail-pre-ow");
        fs::write(ws.path("a"), "original-a\n").unwrap();

        let mut backend = RealDirBackend::new(&ws.dir);
        backend.fail_write = Some("a/fail".to_owned());
        backend.fail_remove_empty_dir = Some("a".to_owned());
        let patch =
            format!("[a#{tag_a}]\nPUT 1.=1:\n+edited-a\nMV a/a\n[a/fail#NEW]\nPUT <1:\n+x\n");
        let err = apply_patch_transactional(&patch, &backend, &EditStore::new())
            .await
            .unwrap_err();
        let PatchExecError::Edit(edit_err) = err else {
            panic!("expected Io edit error, got {err:?}");
        };
        assert!(
            edit_err.message.contains("simulated rmdir failure"),
            "rmdir failure must be surfaced visibly: {}",
            edit_err.message
        );
        let parked = ws
            .root_entries()
            .into_iter()
            .find(|name| name.starts_with(".hashline-swap-"))
            .expect("parked file must retain original bytes when rmdir fails");
        assert_eq!(
            fs::read_to_string(ws.path(&parked)).unwrap(),
            "original-a\n",
            "parked file must retain original bytes, not uncommitted edits"
        );
    }

    // Case B: Failure in Phase 3 AFTER `a/a` was overwritten, combined with a failing
    // `remove_empty_dir`: `Undo::Overwrite("a/a", original)` still runs BEFORE rename/rmdir, so
    // the parked file retains exact original bytes.
    {
        let ws = TempDirWorkspace::new("dir-rb-rmdir-fail-post-ow");
        fs::write(ws.path("a"), "original-a\n").unwrap();
        fs::write(ws.path("d"), "original-d\n").unwrap();

        let mut backend = RealDirBackend::new(&ws.dir);
        backend.fail_remove = Some("d".to_owned());
        backend.fail_remove_empty_dir = Some("a".to_owned());
        let patch = format!("[a#{tag_a}]\nPUT 1.=1:\n+edited-a\nMV a/a\n[d#{tag_d}]\nREM\n");
        let err = apply_patch_transactional(&patch, &backend, &EditStore::new())
            .await
            .unwrap_err();
        let PatchExecError::Edit(edit_err) = err else {
            panic!("expected Io edit error, got {err:?}");
        };
        assert!(
            edit_err.message.contains("simulated rmdir failure"),
            "rmdir failure must be surfaced visibly: {}",
            edit_err.message
        );
        let parked = ws
            .root_entries()
            .into_iter()
            .find(|name| name.starts_with(".hashline-swap-"))
            .expect("parked file must retain original bytes when rmdir fails");
        assert_eq!(
            fs::read_to_string(ws.path(&parked)).unwrap(),
            "original-a\n",
            "parked file must retain original bytes after overwrite undo"
        );
    }
}

#[tokio::test]
async fn ancestor_and_descendant_final_destinations_are_refused() {
    let files = MemoryFiles::new(&[("a", "a\n"), ("x", "x\n")]);
    let store = EditStore::new();
    for patch in [
        "[n#NEW]\nPUT <1:\n+file\n[n/child#NEW]\nPUT <1:\n+child\n",
        "[a#{a}]\nPUT 1.=1:\n+A\n[a/child#NEW]\nPUT <1:\n+child\n",
        "[a#{a}]\nMV a\n[a/child#NEW]\nPUT <1:\n+child\n",
        "[x#{x}]\nMV d/child\n[a#{a}]\nMV d\n",
    ] {
        let error = apply(&files, &store, patch).await.unwrap_err();
        assert!(
            error.starts_with("DestinationCollision"),
            "{patch}: {error}"
        );
    }
    assert_eq!(files.text("a").unwrap(), "a\n");
    assert_eq!(files.text("x").unwrap(), "x\n");
}

#[tokio::test]
async fn destination_collision_error_is_deterministic_across_multiple_collisions() {
    let files = MemoryFiles::default();
    let store = EditStore::new();
    let forward = "\
[a#NEW]
PUT <1:
+root
[a/d#NEW]
PUT <1:
+d
[a/b#NEW]
PUT <1:
+b
[a/c#NEW]
PUT <1:
+c
";
    let reversed = "\
[a/d#NEW]
PUT <1:
+d
[a/c#NEW]
PUT <1:
+c
[a/b#NEW]
PUT <1:
+b
[a#NEW]
PUT <1:
+root
";
    let expected = "DestinationCollision: Conflicting destination paths `a` and `a/b` cannot coexist as both file and directory.";
    for _ in 0..64 {
        assert_eq!(apply(&files, &store, forward).await.unwrap_err(), expected);
        assert_eq!(apply(&files, &store, reversed).await.unwrap_err(), expected);
    }
}

#[tokio::test]
async fn new_file_rejection_records_empty_seen_snapshot_and_blocks_unseen_edit() {
    let files = MemoryFiles::new(&[("a.txt", "secret-line-1\nsecret-line-2\n")]);
    let store = EditStore::new();

    // Probing an existing file with `#NEW` returns its real tag in the rejection message.
    let probe = "[a.txt#NEW]\nPUT <1:\n+attempt\n";
    let err = apply(&files, &store, probe).await.unwrap_err();
    assert!(
        err.starts_with("AlreadyExists:"),
        "expected AlreadyExists rejection, got: {err}"
    );

    let start = err.find("[a.txt#").expect("error contains header tag");
    let tail = err.get(start..).expect("header slice");
    let rel_end = tail.find(']').expect("closing bracket");
    let leaked_header = tail.get(..=rel_end).expect("complete header");

    // Reusing the tag disclosed in the `#NEW` rejection must still fail provenance checks
    // because the caller has never read any lines of `a.txt`.
    let blind_edit = format!("{leaked_header}\nPUT 1.=1:\n+overwritten\n");
    let edit_err = apply(&files, &store, &blind_edit).await.unwrap_err();
    assert!(
        edit_err.starts_with("UnseenLines:"),
        "expected UnseenLines rejection after #NEW probe, got: {edit_err}"
    );
    assert_eq!(
        files.text("a.txt").as_deref(),
        Some("secret-line-1\nsecret-line-2\n"),
        "file content must remain unmodified"
    );

    // Control: once the caller genuinely reads the file lines, editing with that tag succeeds.
    store.record_read("a.txt", "secret-line-1\nsecret-line-2\n", Some(&[1, 2]));
    apply(&files, &store, &blind_edit)
        .await
        .expect("edit succeeds after reading targeted lines");
    assert_eq!(
        files.text("a.txt").as_deref(),
        Some("overwritten\nsecret-line-2\n")
    );
}
