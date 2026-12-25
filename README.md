# `oms-tool-edit`

Pure-Rust, zero-`unsafe` (`#![forbid(unsafe_code)]`) multi-mode code editing tool (`oms/tool-edit`) for **OMS v2 (`oms-next`)**, anchored by the default **Hashline** engine.

## Capabilities

- **4-Hex XXH32 Content Tags (`[PATH#TAG]`)**: Bit-for-bit compatible with `oh-my-soup` hashline tags (XXH32 seed `0`, trailing spaces/tabs/CR stripped per line, lower 16 bits formatted as uppercase 4-hex).
- **Full Hashline DSL (Default Mode)**:
  - `PUT N.=M:` — replace inclusive 1-indexed line range with `+` payload rows
  - `PUT N*:` / `PUT >N*:` — pure-Rust structural block replace / insert-after-block with semantic item classification (`function`, `struct`, `enum`, `trait`, `impl`, `class`, `interface`, `module`, `markdown_section`, `fenced_code_block`, `yaml_block`) and `resolve_enclosing_block_at` interior-line expansion
    - An anchor whose block has no clear start or end is refused, never guessed.
  - `PUT <N:` / `PUT >N:` / `PUT <1:` / `PUT >$:` — insert before/after line, BOF, or EOF
  - `CUT N.=M [@name]` / `CUT N* [@name]` — delete & capture into anonymous or named clipboard registers
  - `PUT <N @name` / `PUT >N @name` / `PUT N.=M @name` / `PUT N* @name` / `PUT >N* @name` — register pastes across sections and tool calls
  - `REM` — delete file (combinable with `CUT` for cross-file moves)
  - `MV DEST` — rename/move file after applying edits
  - `[PATH#NEW]` — exclusive creation of a brand-new file (`RENAME_NOREPLACE`)
- **Selectable Alternate Edit Modes (`EditMode`)**:
  - `Hashline` (default)
  - `Replace` — exact + bounded fuzzy unique substring matching with clear ambiguity diagnostics, `replace_all`, and indentation preservation
  - `Patch` — multi-hunk & multi-file unified diff (`diff --git`, `---`/`+++`/`@@`) and Codex `*** Begin Patch` envelopes
  - `Sloppy` — whitespace/indentation-tolerant anchored block replacement (`@@:open` / `@@:find` / `@@:rep` / `@@:repn` / `@@:before` / `@@:after`) with `…` interior elision
  - `Magic` — deterministic, fail-closed auto-detection of `Hashline`, `Patch`, `Sloppy`, or `Replace` inputs
- **Structured Diff Preview (`EditDiffPreview`)**:
  - Unified diff hunks with enclosing structural header context, exact added/removed line counts, bounded truncation (`max_hunks`, `max_lines`, `max_bytes`), and dry-run `preview_edit_transactional` / `preview_only` support.
- **Deterministic Auto-Repair (`EditAutoRepair`) & `.ipynb` Cell Editing (`edit_notebook_cell`)**:
  - Bounded deterministic stale-tag/line-anchor rebase and whitespace auto-repair that refuses any ambiguous multi-match candidate.
  - Structured Jupyter Notebook (`.ipynb`) cell replace, insert, and delete by 0-based index or cell ID, preserving metadata, outputs, nbformat 4.5 cell IDs, and deterministic JSON formatting.
- **Safety & Atomicity**:
  - Strictly mediated through `oms_sdk::HostCapProxy` (`fs_read`, `fs_write`, `fs_remove`, `fs_rename`) — never accesses the host filesystem directly.
  - Multi-file staging across all modes: parses, validates tags/matches, resolves blocks/clipboard, checks boundary echoes and seen-line provenance, and applies all sections in memory before committing a single byte to the broker.
  - Compares each file with the checked version right before it changes it (TOCTOU refusal), and undoes earlier steps if any commit step fails.
  - Preserves original UTF-8 BOM and `LF` vs `CRLF` line endings.
  - Bounded LRU `EditStore` with stale-tag anchor relocation hints, seen-line provenance guard, transactional clipboard registers, and no-op loop guard (`NOOP_HARD_LIMIT = 3`).
  - Limits: 4 MiB per file, 64 MiB of files and pastes per patch, and 64 named registers with 16 MiB per session. Long summaries are cut with a notice.
