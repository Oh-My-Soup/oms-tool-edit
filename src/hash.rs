//! Pure-Rust standard XXH32, XXH64, and hashline content-tag formatting helpers.
//!
//! Matches upstream `oh-my-soup/crates/edit/src/store.rs::file_hash` bit-for-bit:
//! XXH32(seed = 0) over LF-normalized text with trailing `[' ', '\t', '\r']`
//! stripped from each line, formatted as uppercase 4-hex (`digest & 0xffff`).

use std::fmt::Write as _;

/// Number of hexadecimal characters in a hashline snapshot tag.
pub const FILE_HASH_LENGTH: usize = 4;

/// Sentinel tag used to create a brand-new file exclusively (`[path#NEW]`).
pub const NEW_FILE_TAG: &str = "NEW";

// Standard xxHash32 primes (Yann Collet xxHash specification v0.1.1).
const PRIME32_1: u32 = 0x9E37_79B1;
const PRIME32_2: u32 = 0x85EB_CA77;
const PRIME32_3: u32 = 0xC2B2_AE3D;
const PRIME32_4: u32 = 0x27D4_EB2F;
const PRIME32_5: u32 = 0x1656_67B1;

// Standard xxHash64 primes (used for stable 64-bit patch payload keys).
const PRIME64_1: u64 = 0x9E37_79B1_85EB_CA87;
const PRIME64_2: u64 = 0xC2B2_AE3D_27D4_EB4F;
const PRIME64_3: u64 = 0x1656_67B1_9E37_79F9;
const PRIME64_4: u64 = 0x85EB_CA77_C2B2_AE63;
const PRIME64_5: u64 = 0x27D4_EB2F_1656_67C5;

/// Streaming pure-Rust XXH32 hasher conforming strictly to the xxHash32 specification.
#[derive(Debug, Clone)]
pub struct Xxh32 {
    seed: u32,
    total_len: u64,
    v1: u32,
    v2: u32,
    v3: u32,
    v4: u32,
    mem: [u8; 16],
    mem_size: usize,
}

impl Xxh32 {
    #[must_use]
    pub const fn new(seed: u32) -> Self {
        Self {
            seed,
            total_len: 0,
            v1: seed.wrapping_add(PRIME32_1).wrapping_add(PRIME32_2),
            v2: seed.wrapping_add(PRIME32_2),
            v3: seed,
            v4: seed.wrapping_sub(PRIME32_1),
            mem: [0u8; 16],
            mem_size: 0,
        }
    }

    pub fn update(&mut self, mut input: &[u8]) {
        if input.is_empty() {
            return;
        }
        self.total_len = self.total_len.wrapping_add(input.len() as u64);

        // Fill partial 16-byte stripe buffer if non-empty.
        if self.mem_size > 0 {
            let needed = 16 - self.mem_size;
            if let Some((head, tail)) = input.split_at_checked(needed) {
                if let Some(dst) = self.mem.get_mut(self.mem_size..) {
                    dst.copy_from_slice(head);
                }
                let block = self.mem;
                self.process_stripe(&block);
                self.mem_size = 0;
                input = tail;
            } else {
                if let Some(dst) = self.mem.get_mut(self.mem_size..self.mem_size + input.len()) {
                    dst.copy_from_slice(input);
                }
                self.mem_size += input.len();
                return;
            }
        }

        // Process full 16-byte stripes directly from input.
        while let Some((stripe, rest)) = input.split_first_chunk::<16>() {
            self.process_stripe(stripe);
            input = rest;
        }

        // Buffer trailing bytes (< 16).
        if !input.is_empty() {
            if let Some(dst) = self.mem.get_mut(..input.len()) {
                dst.copy_from_slice(input);
            }
            self.mem_size = input.len();
        }
    }

    #[must_use]
    pub fn digest(&self) -> u32 {
        let mut h32 = if self.total_len >= 16 {
            self.v1
                .rotate_left(1)
                .wrapping_add(self.v2.rotate_left(7))
                .wrapping_add(self.v3.rotate_left(12))
                .wrapping_add(self.v4.rotate_left(18))
        } else {
            self.seed.wrapping_add(PRIME32_5)
        };

        #[expect(
            clippy::cast_possible_truncation,
            reason = "XXH32 specification adds total_len modulo 2^32"
        )]
        {
            h32 = h32.wrapping_add(self.total_len as u32);
        }

        let mut rem = self.mem.get(..self.mem_size).unwrap_or(&[]);
        while let Some((chunk, rest)) = rem.split_first_chunk::<4>() {
            let lane = u32::from_le_bytes(*chunk);
            h32 = h32
                .wrapping_add(lane.wrapping_mul(PRIME32_3))
                .rotate_left(17)
                .wrapping_mul(PRIME32_4);
            rem = rest;
        }

        for &byte in rem {
            h32 = h32
                .wrapping_add(u32::from(byte).wrapping_mul(PRIME32_5))
                .rotate_left(11)
                .wrapping_mul(PRIME32_1);
        }

        h32 ^= h32 >> 15;
        h32 = h32.wrapping_mul(PRIME32_2);
        h32 ^= h32 >> 13;
        h32 = h32.wrapping_mul(PRIME32_3);
        h32 ^= h32 >> 16;
        h32
    }

    #[inline]
    fn process_stripe(&mut self, stripe: &[u8; 16]) {
        self.v1 = xxh32_round(
            self.v1,
            u32::from_le_bytes([stripe[0], stripe[1], stripe[2], stripe[3]]),
        );
        self.v2 = xxh32_round(
            self.v2,
            u32::from_le_bytes([stripe[4], stripe[5], stripe[6], stripe[7]]),
        );
        self.v3 = xxh32_round(
            self.v3,
            u32::from_le_bytes([stripe[8], stripe[9], stripe[10], stripe[11]]),
        );
        self.v4 = xxh32_round(
            self.v4,
            u32::from_le_bytes([stripe[12], stripe[13], stripe[14], stripe[15]]),
        );
    }
}

#[inline]
const fn xxh32_round(acc: u32, lane: u32) -> u32 {
    acc.wrapping_add(lane.wrapping_mul(PRIME32_2))
        .rotate_left(13)
        .wrapping_mul(PRIME32_1)
}

/// One-shot pure-Rust XXH32 helper.
#[must_use]
pub fn xxh32(input: &[u8], seed: u32) -> u32 {
    let mut hasher = Xxh32::new(seed);
    hasher.update(input);
    hasher.digest()
}

/// One-shot pure-Rust XXH64 helper for stable 64-bit patch payload deduplication keys.
#[must_use]
pub fn xxh64(input: &[u8], seed: u64) -> u64 {
    let len = input.len();
    let mut rem = input;
    let mut h64 = if rem.len() >= 32 {
        let mut v1 = seed.wrapping_add(PRIME64_1).wrapping_add(PRIME64_2);
        let mut v2 = seed.wrapping_add(PRIME64_2);
        let mut v3 = seed;
        let mut v4 = seed.wrapping_sub(PRIME64_1);
        while let Some((stripe, rest)) = rem.split_first_chunk::<32>() {
            let [lane1, lane2, lane3, lane4] = read_le_u64_stripe(stripe);
            v1 = xxh64_round(v1, lane1);
            v2 = xxh64_round(v2, lane2);
            v3 = xxh64_round(v3, lane3);
            v4 = xxh64_round(v4, lane4);
            rem = rest;
        }
        let mut acc = v1
            .rotate_left(1)
            .wrapping_add(v2.rotate_left(7))
            .wrapping_add(v3.rotate_left(12))
            .wrapping_add(v4.rotate_left(18));
        acc = xxh64_merge_round(acc, v1);
        acc = xxh64_merge_round(acc, v2);
        acc = xxh64_merge_round(acc, v3);
        acc = xxh64_merge_round(acc, v4);
        acc
    } else {
        seed.wrapping_add(PRIME64_5)
    };

    h64 = h64.wrapping_add(len as u64);

    while let Some((chunk, rest)) = rem.split_first_chunk::<8>() {
        let k1 = xxh64_round(0, u64::from_le_bytes(*chunk));
        h64 ^= k1;
        h64 = h64
            .rotate_left(27)
            .wrapping_mul(PRIME64_1)
            .wrapping_add(PRIME64_4);
        rem = rest;
    }
    if let Some((chunk, rest)) = rem.split_first_chunk::<4>() {
        let lane = u64::from(u32::from_le_bytes(*chunk));
        h64 ^= lane.wrapping_mul(PRIME64_1);
        h64 = h64
            .rotate_left(23)
            .wrapping_mul(PRIME64_2)
            .wrapping_add(PRIME64_3);
        rem = rest;
    }
    for &byte in rem {
        h64 ^= u64::from(byte).wrapping_mul(PRIME64_5);
        h64 = h64.rotate_left(11).wrapping_mul(PRIME64_1);
    }

    h64 ^= h64 >> 33;
    h64 = h64.wrapping_mul(PRIME64_2);
    h64 ^= h64 >> 29;
    h64 = h64.wrapping_mul(PRIME64_3);
    h64 ^= h64 >> 32;
    h64
}

#[inline]
const fn read_le_u64_stripe(stripe: &[u8; 32]) -> [u64; 4] {
    [
        u64::from_le_bytes([
            stripe[0], stripe[1], stripe[2], stripe[3], stripe[4], stripe[5], stripe[6], stripe[7],
        ]),
        u64::from_le_bytes([
            stripe[8], stripe[9], stripe[10], stripe[11], stripe[12], stripe[13], stripe[14],
            stripe[15],
        ]),
        u64::from_le_bytes([
            stripe[16], stripe[17], stripe[18], stripe[19], stripe[20], stripe[21], stripe[22],
            stripe[23],
        ]),
        u64::from_le_bytes([
            stripe[24], stripe[25], stripe[26], stripe[27], stripe[28], stripe[29], stripe[30],
            stripe[31],
        ]),
    ]
}

#[inline]
const fn xxh64_round(acc: u64, lane: u64) -> u64 {
    acc.wrapping_add(lane.wrapping_mul(PRIME64_2))
        .rotate_left(31)
        .wrapping_mul(PRIME64_1)
}

#[inline]
const fn xxh64_merge_round(mut acc: u64, val: u64) -> u64 {
    let val = xxh64_round(0, val);
    acc ^= val;
    acc.wrapping_mul(PRIME64_1).wrapping_add(PRIME64_4)
}

/// Compute the 4-hex uppercase hashline content tag matching upstream `oh-my-soup`.
///
/// Expects LF-normalized, BOM-stripped text (also strips any stray trailing `\r`, spaces,
/// or tabs on every line while preserving `\n` separators).
#[must_use]
pub fn file_hash(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut hasher = Xxh32::new(0);
    let mut run_start = 0usize;
    let mut line_start = 0usize;
    for segment in text.split_inclusive('\n') {
        let line = segment.strip_suffix('\n').unwrap_or(segment);
        let kept = line.trim_end_matches([' ', '\t', '\r']).len();
        if kept < line.len() {
            if let Some(chunk) = bytes.get(run_start..line_start + kept) {
                hasher.update(chunk);
            }
            run_start = line_start + line.len();
        }
        line_start += segment.len();
    }
    if let Some(tail) = bytes.get(run_start..) {
        hasher.update(tail);
    }
    format!("{:04X}", hasher.digest() & 0xffff)
}

/// Compute a stable 64-bit key for raw patch input.
#[must_use]
pub fn payload_hash(text: &str) -> u64 {
    xxh64(text.as_bytes(), 0)
}

/// Whether `tag` is a valid 4-hex snapshot tag (case-insensitive hex digits).
#[must_use]
pub fn is_snapshot_tag(tag: &str) -> bool {
    tag.len() == FILE_HASH_LENGTH && tag.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// Format a hashline file section header `[path#TAG]` (quoting `path` if it contains
/// whitespace, `#`, or `]`).
#[must_use]
pub fn format_hashline_header(path: &str, tag: &str) -> String {
    if path
        .chars()
        .any(|ch| ch.is_whitespace() || ch == '#' || ch == ']' || ch == '"')
    {
        let escaped = path.replace('\\', "\\\\").replace('"', "\\\"");
        format!("[\"{escaped}\"#{tag}]")
    } else {
        format!("[{path}#{tag}]")
    }
}

/// Format one numbered source line (`N:line`).
#[must_use]
pub fn format_numbered_line(line_number: u32, line: &str) -> String {
    format!("{line_number}:{line}")
}

/// Format every LF-delimited row with 1-based line numbers starting at `start_line`.
#[must_use]
pub fn format_numbered_lines(text: &str, start_line: u32) -> String {
    let lines = split_addressable_file_lines(text);
    let mut output = String::with_capacity(text.len() + lines.len() * 6);
    for (idx, line) in lines.iter().enumerate() {
        if idx > 0 {
            output.push('\n');
        }
        let num = start_line.saturating_add(u32::try_from(idx).unwrap_or(u32::MAX));
        #[expect(
            clippy::let_underscore_must_use,
            reason = "writing into String is infallible"
        )]
        let _ = write!(output, "{num}:{line}");
    }
    output
}

/// Split LF-normalized text into addressable lines (omitting the empty sentinel after a
/// terminal `\n`, matching upstream `split_addressable_file_lines`).
#[must_use]
pub fn split_addressable_file_lines(text: &str) -> Vec<&str> {
    if text.is_empty() {
        return Vec::new();
    }
    let mut lines: Vec<&str> = text.split('\n').collect();
    if text.ends_with('\n') {
        lines.pop();
    }
    lines
}
