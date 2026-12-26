//! Session-scoped LRU snapshot store, seen-line provenance, transactional clipboard
//! registers, and no-op loop guard.

use std::{
    collections::{BTreeSet, HashMap, VecDeque},
    hash::{DefaultHasher, Hash, Hasher},
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

use crate::{
    clipboard::byte_len,
    error::{EditError, Rejection},
    hash::{file_hash, is_same_version, version_id},
    text::split_lines,
    types::saturating_u32,
};

/// Retained path count before LRU eviction.
const DEFAULT_MAX_PATHS: usize = 256;

/// Full-file versions retained per path.
const DEFAULT_MAX_VERSIONS_PER_PATH: usize = 4;

/// Tags remembered per path past version eviction so stale-tag diagnostics remain accurate.
const MAX_ISSUED_TAGS_PER_PATH: usize = 64;

/// Global ceiling on retained snapshot text allocations (64 MiB).
const DEFAULT_MAX_TOTAL_BYTES: usize = 64 * 1024 * 1024;

/// Files larger than this are never retained in full inside the snapshot store (4 MiB).
const MAX_SNAPSHOT_FILE_BYTES: usize = 4 * 1024 * 1024;

/// Consecutive identical no-op edits before the loop guard escalates to a hard stop.
pub const NOOP_HARD_LIMIT: u32 = 3;

/// Named registers that one session can hold.
const MAX_REGISTERS: usize = 64;

/// Bytes that the named registers of one session can hold together (16 MiB).
const MAX_REGISTER_BYTES: usize = 16 * 1024 * 1024;

/// One observed full-file version for a canonical relative path.
#[derive(Debug, Clone)]
pub struct Snapshot {
    pub(crate) text: Arc<str>,
    pub(crate) hash: String,
    /// Displayed 1-indexed line numbers when read provenance was recorded.
    pub(crate) seen_lines: Option<Arc<BTreeSet<u32>>>,
}

/// Transactional clipboard registers threaded across sections and persisted across calls.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Clipboard {
    /// Latest anonymous cut within the active batch.
    pub(crate) lines: Option<Vec<String>>,
    /// Named registers (`@name`), persisted across committed tool calls.
    pub named: HashMap<String, Vec<String>>,
    /// Unconsumed anonymous cut descriptions (to reject ambiguous multiple anonymous cuts).
    pub(crate) pending_anon_cuts: Vec<String>,
}

impl Clipboard {
    /// Refuse registers that take more memory than a session may keep. A register can be the only
    /// copy of lines that were cut, so none is dropped to make room.
    pub(crate) fn check_limits(&self) -> Result<(), EditError> {
        let count = self.named.len();
        let bytes = self
            .named
            .values()
            .fold(0_usize, |sum, rows| sum.saturating_add(byte_len(rows)));
        if count <= MAX_REGISTERS && bytes <= MAX_REGISTER_BYTES {
            return Ok(());
        }
        Err(EditError::rejected(
            Rejection::Clipboard,
            format!(
                "The named registers would hold {count} registers with {bytes} bytes (at most {MAX_REGISTERS} registers with {MAX_REGISTER_BYTES} bytes). Reuse the name of a register that you no longer need."
            ),
        ))
    }
}

/// A tag that was given out, and the version of the file that it stood for.
#[derive(Debug, PartialEq, Eq)]
struct IssuedTag {
    tag: String,
    version: u64,
}

#[derive(Debug, Default)]
struct PathHistory {
    /// Newest-last bounded queue of retained full-file snapshots.
    versions: VecDeque<Snapshot>,
    /// Bounded queue of tags issued for this path (survives version eviction).
    issued_tags: VecDeque<IssuedTag>,
}

impl PathHistory {
    fn total_bytes(&self) -> usize {
        self.versions.iter().map(|snap| snap.text.len()).sum()
    }

    fn record_issued_tag(&mut self, tag: &str, version: u64) {
        let issued = IssuedTag {
            tag: tag.to_owned(),
            version,
        };
        self.issued_tags.retain(|earlier| *earlier != issued);
        self.issued_tags.push_back(issued);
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

    fn lock(&self) -> MutexGuard<'_, StoreInner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn with_limits(max_paths: usize, max_versions_per_path: usize, max_total_bytes: usize) -> Self {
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
    pub(crate) fn record_snapshot(
        &self,
        path: &str,
        lf_text: &str,
        seen_lines: Option<BTreeSet<u32>>,
    ) -> String {
        let hash = file_hash(lf_text);
        let version = version_id(lf_text);
        let mut guard = self.lock();

        if lf_text.len() > MAX_SNAPSHOT_FILE_BYTES {
            let hist = guard.paths.entry(path.to_owned()).or_default();
            hist.record_issued_tag(&hash, version);
            guard.touch_lru(path);
            guard.evict_if_needed(path);
            return hash;
        }

        let max_versions = guard.max_versions_per_path;
        let hist = guard.paths.entry(path.to_owned()).or_default();
        let bytes_before = hist.total_bytes();
        hist.record_issued_tag(&hash, version);

        let known = hist
            .versions
            .iter()
            .position(|version| version.hash == hash && is_same_version(&version.text, lf_text))
            .and_then(|pos| hist.versions.remove(pos));
        let seen_lines = match (
            known.as_ref().and_then(|known| known.seen_lines.clone()),
            seen_lines,
        ) {
            (Some(earlier), Some(now)) => {
                let mut merged = (*earlier).clone();
                merged.extend(now);
                Some(Arc::new(merged))
            }
            (earlier, now) => now.map(Arc::new).or(earlier),
        };
        let text = match known {
            Some(known) if *known.text == *lf_text => known.text,
            _ => Arc::from(lf_text),
        };
        hist.versions.push_back(Snapshot {
            text,
            hash: hash.clone(),
            seen_lines,
        });
        while hist.versions.len() > max_versions {
            hist.versions.pop_front();
        }
        let bytes_after = hist.total_bytes();

        guard.total_bytes = guard
            .total_bytes
            .saturating_sub(bytes_before)
            .saturating_add(bytes_after);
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
            (1..=saturating_u32(split_lines(lf_text).0.len())).collect()
        };
        self.record_snapshot(path, lf_text, Some(seen))
    }

    /// Look up a retained snapshot by canonical path and 4-hex tag (case-insensitive).
    #[must_use]
    pub fn by_hash(&self, path: &str, tag: &str) -> Option<Snapshot> {
        let upper = tag.to_ascii_uppercase();
        let guard = self.lock();
        guard
            .paths
            .get(path)?
            .versions
            .iter()
            .rev()
            .find(|ver| ver.hash == upper)
            .cloned()
    }

    /// Return recorded seen-line provenance for the exact stored version matching `lf_text`.
    #[must_use]
    pub(crate) fn seen_lines_for(&self, path: &str, lf_text: &str) -> Option<Arc<BTreeSet<u32>>> {
        let hash = file_hash(lf_text);
        let guard = self.lock();
        guard
            .paths
            .get(path)?
            .versions
            .iter()
            .rev()
            .find(|ver| {
                ver.hash == hash && is_same_version(&ver.text, lf_text) && *ver.text == *lf_text
            })
            .and_then(|ver| ver.seen_lines.clone())
    }

    /// Whether `path` ever issued `tag` in this session (even if full text was evicted).
    #[must_use]
    pub(crate) fn issued_hash(&self, path: &str, tag: &str) -> bool {
        let upper = tag.to_ascii_uppercase();
        let guard = self.lock();
        guard
            .paths
            .get(path)
            .is_some_and(|hist| hist.issued_tags.iter().any(|issued| issued.tag == upper))
    }

    /// Whether `tag` was given out for a version of `path` other than `lf_text`. A patch with this
    /// tag can be meant for that version.
    pub(crate) fn has_other_version(&self, path: &str, tag: &str, lf_text: &str) -> bool {
        let upper = tag.to_ascii_uppercase();
        let version = version_id(lf_text);
        self.lock().paths.get(path).is_some_and(|hist| {
            hist.issued_tags
                .iter()
                .any(|issued| issued.tag == upper && issued.version != version)
        })
    }

    /// From now on `tag` only stands for `lf_text`, because a refusal has just shown it.
    pub(crate) fn settle_tag(&self, path: &str, tag: &str, lf_text: &str) {
        let upper = tag.to_ascii_uppercase();
        let version = version_id(lf_text);
        if let Some(hist) = self.lock().paths.get_mut(path) {
            hist.issued_tags
                .retain(|issued| issued.tag != upper || issued.version == version);
        }
    }

    /// Return all paths in the store that have issued `tag` (for wrong-file tag diagnostics).
    #[must_use]
    pub(crate) fn paths_with_hash(&self, tag: &str) -> Vec<String> {
        let upper = tag.to_ascii_uppercase();
        let guard = self.lock();
        let mut matches: Vec<String> = guard
            .paths
            .iter()
            .filter(|(_, hist)| {
                hist.issued_tags.iter().any(|issued| issued.tag == upper)
                    || hist.versions.iter().any(|ver| ver.hash == upper)
            })
            .map(|(path, _)| path.clone())
            .collect();
        matches.sort();
        matches
    }

    /// Remove all snapshot state of a path that no longer exists.
    pub(crate) fn remove_path(&self, path: &str) {
        let mut guard = self.lock();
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
        let guard = self.lock();
        Clipboard {
            named: guard.clipboard.named.clone(),
            ..Clipboard::default()
        }
    }

    /// Commit named registers from a completed batch into the shared store.
    pub(crate) fn commit_clipboard(&self, batch: Clipboard) {
        let mut guard = self.lock();
        guard.clipboard.named.extend(batch.named);
    }

    /// Record that `raw_patch` changed nothing in `path`.
    /// Returns the consecutive identical no-op count (`>= 1`).
    pub(crate) fn record_noop(&self, path: &str, raw_patch: &str) -> u32 {
        let mut hasher = DefaultHasher::new();
        raw_patch.hash(&mut hasher);
        let payload_hash = hasher.finish();
        let mut guard = self.lock();
        if guard.noop_streaks.len() >= guard.max_paths && !guard.noop_streaks.contains_key(path) {
            // Only consecutive attempts count, so old streaks are not worth keeping.
            guard.noop_streaks.clear();
        }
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
    pub(crate) fn clear_noop(&self, path: &str) {
        let mut guard = self.lock();
        guard.noop_streaks.remove(path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn colliding_versions_retain_independent_seen_lines() {
        let mut by_tag = HashMap::new();
        let (first, second) = (0..)
            .map(|n| format!("version {n}\nend\n"))
            .find_map(|text| {
                by_tag
                    .insert(file_hash(&text), text.clone())
                    .map(|earlier| (earlier, text))
            })
            .expect("16 bits collide");
        let tag = file_hash(&first);
        let store = EditStore::new();

        store.record_read("a.txt", &first, Some(&[1]));
        store.record_read("a.txt", &second, Some(&[2]));
        store.record_read("a.txt", &first, Some(&[2]));

        let snapshot = store.by_hash("a.txt", &tag).expect("snapshot is retained");
        assert!(is_same_version(&snapshot.text, &first));
        assert_eq!(
            snapshot
                .seen_lines
                .as_deref()
                .map(BTreeSet::iter)
                .into_iter()
                .flatten()
                .copied()
                .collect::<Vec<_>>(),
            [1, 2]
        );
    }
}
