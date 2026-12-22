//! Session-scoped LRU snapshot store, seen-line provenance, transactional clipboard
//! registers, and no-op loop guard.

use std::{
    collections::{BTreeSet, HashMap, VecDeque},
    sync::{Arc, Mutex},
};

use crate::hash::file_hash;

/// Retained path count before LRU eviction.
pub const DEFAULT_MAX_PATHS: usize = 256;

/// Full-file versions retained per path.
pub const DEFAULT_MAX_VERSIONS_PER_PATH: usize = 4;

/// Tags remembered per path past version eviction so stale-tag diagnostics remain accurate.
const MAX_ISSUED_TAGS_PER_PATH: usize = 64;

/// Global ceiling on retained snapshot text allocations (64 MiB).
pub const DEFAULT_MAX_TOTAL_BYTES: usize = 64 * 1024 * 1024;

/// Files larger than this are never retained in full inside the snapshot store (4 MiB).
pub const MAX_SNAPSHOT_FILE_BYTES: u64 = 4 * 1024 * 1024;

/// Consecutive identical no-op edits before the loop guard escalates to a hard stop.
pub const NOOP_HARD_LIMIT: u32 = 3;

/// One observed full-file version for a canonical relative path.
#[derive(Debug, Clone)]
pub struct Snapshot {
    pub path: String,
    pub text: Arc<str>,
    pub hash: String,
    /// Displayed 1-indexed line numbers when read provenance was recorded.
    pub seen_lines: Option<Arc<BTreeSet<u32>>>,
}

/// Transactional clipboard registers threaded across sections and persisted across calls.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Clipboard {
    /// Latest anonymous cut within the active batch.
    pub lines: Option<Vec<String>>,
    /// Named registers (`@name`), persisted across committed tool calls.
    pub named: HashMap<String, Vec<String>>,
    /// Unconsumed anonymous cut descriptions (to reject ambiguous multiple anonymous cuts).
    pub pending_anon_cuts: Vec<String>,
}

impl Clipboard {
    /// Start a new patch batch retaining ONLY previously committed named registers.
    #[must_use]
    pub fn start_batch(source: &Self) -> Self {
        Self {
            lines: None,
            named: source.named.clone(),
            pending_anon_cuts: Vec::new(),
        }
    }

    /// Create an isolated transactional copy for staging.
    #[must_use]
    pub fn fork(&self) -> Self {
        self.clone()
    }

    /// Commit named registers produced by a successful patch batch.
    pub fn commit_from(&mut self, fork: &Self) {
        self.named.extend(fork.named.clone());
    }
}

#[derive(Debug, Default)]
struct PathHistory {
    /// Newest-last bounded queue of retained full-file snapshots.
    versions: VecDeque<Snapshot>,
    /// Bounded queue of tags issued for this path (survives version eviction).
    issued_tags: VecDeque<String>,
}

impl PathHistory {
    fn total_bytes(&self) -> usize {
        self.versions.iter().map(|snap| snap.text.len()).sum()
    }

    fn record_issued_tag(&mut self, tag: &str) {
        if let Some(pos) = self.issued_tags.iter().position(|issued| issued == tag) {
            self.issued_tags.remove(pos);
        }
        self.issued_tags.push_back(tag.to_owned());
        while self.issued_tags.len() > MAX_ISSUED_TAGS_PER_PATH {
            self.issued_tags.pop_front();
        }
    }
}

#[derive(Debug)]
struct StoreInner {
    max_paths: usize,
    max_versions_per_path: usize,
    max_total_bytes: usize,
    total_bytes: usize,
    /// LRU order of canonical paths (oldest at front, most recently used at back).
    lru: VecDeque<String>,
    paths: HashMap<String, PathHistory>,
    clipboard: Clipboard,
    /// Per-path consecutive identical no-op `(payload_hash, count)`.
    noop_streaks: HashMap<String, (u64, u32)>,
}

impl StoreInner {
    fn new(max_paths: usize, max_versions_per_path: usize, max_total_bytes: usize) -> Self {
        Self {
            max_paths: max_paths.max(1),
            max_versions_per_path: max_versions_per_path.max(1),
            max_total_bytes: max_total_bytes.max(1024),
            total_bytes: 0,
            lru: VecDeque::new(),
            paths: HashMap::new(),
            clipboard: Clipboard::default(),
            noop_streaks: HashMap::new(),
        }
    }

    fn touch_lru(&mut self, path: &str) {
        if let Some(pos) = self.lru.iter().position(|entry| entry == path) {
            self.lru.remove(pos);
        }
        self.lru.push_back(path.to_owned());
    }

    fn evict_if_needed(&mut self, protected: &str) {
        while self.paths.len() > self.max_paths || self.total_bytes > self.max_total_bytes {
            let candidate = self
                .lru
                .iter()
                .position(|entry| entry != protected)
                .and_then(|pos| self.lru.remove(pos));
            let Some(victim) = candidate else {
                break;
            };
            if let Some(hist) = self.paths.remove(&victim) {
                self.total_bytes = self.total_bytes.saturating_sub(hist.total_bytes());
            }
            self.noop_streaks.remove(&victim);
        }
    }
}

/// Thread-safe session-scoped hashline snapshot & register store.
#[derive(Debug, Clone)]
pub struct EditStore {
    inner: Arc<Mutex<StoreInner>>,
}

impl Default for EditStore {
    fn default() -> Self {
        Self::new()
    }
}

impl EditStore {
    #[must_use]
    pub fn new() -> Self {
        Self::with_limits(
            DEFAULT_MAX_PATHS,
            DEFAULT_MAX_VERSIONS_PER_PATH,
            DEFAULT_MAX_TOTAL_BYTES,
        )
    }

    #[must_use]
    pub fn with_limits(
        max_paths: usize,
        max_versions_per_path: usize,
        max_total_bytes: usize,
    ) -> Self {
        Self {
            inner: Arc::new(Mutex::new(StoreInner::new(
                max_paths,
                max_versions_per_path,
                max_total_bytes,
            ))),
        }
    }

    /// Record a full-file LF-normalized snapshot and optional seen-line provenance.
    ///
    /// Returns the computed 4-hex uppercase content tag.
    pub fn record_snapshot(
        &self,
        path: &str,
        lf_text: &str,
        seen_lines: Option<BTreeSet<u32>>,
    ) -> String {
        let hash = file_hash(lf_text);
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        if (lf_text.len() as u64) > MAX_SNAPSHOT_FILE_BYTES {
            let hist = guard.paths.entry(path.to_owned()).or_default();
            hist.record_issued_tag(&hash);
            guard.touch_lru(path);
            guard.evict_if_needed(path);
            return hash;
        }

        let mut total_delta_sub = 0usize;
        let mut total_delta_add = 0usize;
        {
            let max_versions = guard.max_versions_per_path;
            let hist = guard.paths.entry(path.to_owned()).or_default();
            hist.record_issued_tag(&hash);

            if let Some(mut existing) = hist
                .versions
                .iter()
                .position(|ver| ver.hash == hash)
                .and_then(|pos| hist.versions.remove(pos))
            {
                // Merge seen lines when additional windows of the same version are read.
                match (existing.seen_lines.as_ref(), seen_lines) {
                    (Some(old_set), Some(new_set)) => {
                        let mut merged = (**old_set).clone();
                        merged.extend(new_set);
                        existing.seen_lines = Some(Arc::new(merged));
                    }
                    (None, Some(new_set)) => {
                        existing.seen_lines = Some(Arc::new(new_set));
                    }
                    _ => {}
                }
                hist.versions.push_back(existing);
            } else {
                let text_arc: Arc<str> = Arc::from(lf_text);
                total_delta_add += text_arc.len();
                hist.versions.push_back(Snapshot {
                    path: path.to_owned(),
                    text: text_arc,
                    hash: hash.clone(),
                    seen_lines: seen_lines.map(Arc::new),
                });
                while hist.versions.len() > max_versions {
                    if let Some(evicted) = hist.versions.pop_front() {
                        total_delta_sub += evicted.text.len();
                    }
                }
            }
        }

        guard.total_bytes = guard
            .total_bytes
            .saturating_sub(total_delta_sub)
            .saturating_add(total_delta_add);
        guard.touch_lru(path);
        guard.evict_if_needed(path);
        hash
    }

    /// Record a read of `path` with full LF-normalized text and the set of 1-indexed lines
    /// that were displayed to the caller (`None` means all lines were displayed).
    pub fn record_read(
        &self,
        path: &str,
        lf_text: &str,
        displayed_lines: Option<&[u32]>,
    ) -> String {
        let seen = if let Some(lines) = displayed_lines {
            lines.iter().copied().collect()
        } else {
            let count = u32::try_from(crate::hash::split_addressable_file_lines(lf_text).len())
                .unwrap_or(u32::MAX);
            (1..=count).collect()
        };
        self.record_snapshot(path, lf_text, Some(seen))
    }

    /// Look up a retained snapshot by canonical path and 4-hex tag (case-insensitive).
    #[must_use]
    pub fn by_hash(&self, path: &str, tag: &str) -> Option<Snapshot> {
        let upper = tag.to_ascii_uppercase();
        let guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard
            .paths
            .get(path)?
            .versions
            .iter()
            .rev()
            .find(|ver| ver.hash == upper)
            .cloned()
    }

    /// Whether `path` ever issued `tag` in this session (even if full text was evicted).
    #[must_use]
    pub fn issued_hash(&self, path: &str, tag: &str) -> bool {
        let upper = tag.to_ascii_uppercase();
        let guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard
            .paths
            .get(path)
            .is_some_and(|hist| hist.issued_tags.iter().any(|issued| issued == &upper))
    }

    /// Return all paths in the store that have issued `tag` (for wrong-file tag diagnostics).
    #[must_use]
    pub fn paths_with_hash(&self, tag: &str) -> Vec<String> {
        let upper = tag.to_ascii_uppercase();
        let guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut matches: Vec<String> = guard
            .paths
            .iter()
            .filter(|(_, hist)| {
                hist.issued_tags.iter().any(|issued| issued == &upper)
                    || hist.versions.iter().any(|ver| ver.hash == upper)
            })
            .map(|(path, _)| path.clone())
            .collect();
        matches.sort();
        matches
    }

    /// Remove all snapshot state for a deleted path (or move it to a new destination).
    pub fn remove_path(&self, path: &str) {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(hist) = guard.paths.remove(path) {
            guard.total_bytes = guard.total_bytes.saturating_sub(hist.total_bytes());
        }
        if let Some(pos) = guard.lru.iter().position(|entry| entry == path) {
            guard.lru.remove(pos);
        }
        guard.noop_streaks.remove(path);
    }

    /// Start a new transactional clipboard batch containing committed named registers.
    #[must_use]
    pub fn start_clipboard_batch(&self) -> Clipboard {
        let guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Clipboard::start_batch(&guard.clipboard)
    }

    /// Commit named registers from a completed batch into the shared store.
    pub fn commit_clipboard(&self, batch: &Clipboard) {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.clipboard.commit_from(batch);
    }

    /// Record a byte-identical no-op attempt for `(path, payload_hash)`.
    /// Returns the consecutive identical no-op count (`>= 1`).
    pub fn record_noop(&self, path: &str, payload_hash: u64) -> u32 {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let entry = guard
            .noop_streaks
            .entry(path.to_owned())
            .or_insert((payload_hash, 0));
        if entry.0 == payload_hash {
            entry.1 = entry.1.saturating_add(1);
        } else {
            *entry = (payload_hash, 1);
        }
        entry.1
    }

    /// Clear any active no-op streak for `path` after a genuine change succeeds.
    pub fn clear_noop(&self, path: &str) {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.noop_streaks.remove(path);
    }
}
