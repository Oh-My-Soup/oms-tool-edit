# `oms-tool-edit`

Pure-Rust, zero-`unsafe` (`#![forbid(unsafe_code)]`) **Hashline Edit** tool (`oms/tool-edit`) for **OMS v2 (`oms-next`)**.

## Capabilities

- **4-Hex XXH32 Content Tags (`[PATH#TAG]`)**: Bit-for-bit compatible with `oh-my-soup` hashline tags (XXH32 seed `0`, trailing spaces/tabs/CR stripped per line, lower 16 bits formatted as uppercase 4-hex).
- **Full Hashline DSL**:
  - `PUT N.=M:` — replace inclusive 1-indexed line range with `+` payload rows
  - `PUT N*:` / `PUT >N*:` — pure-Rust structural block replace / insert-after-block (brace languages with string/comment/raw-string lexing & decorator/attribute/doc-comment attachment, Python/YAML indentation blocks, Markdown heading sections)
    - An anchor whose block has no clear start or end is refused, never guessed.
  - `PUT <N:` / `PUT >N:` / `PUT <1:` / `PUT >$:` — insert before/after line, BOF, or EOF
  - `CUT N.=M [@name]` / `CUT N* [@name]` — delete & capture into anonymous or named clipboard registers
  - `PUT <N @name` / `PUT >N @name` / `PUT N.=M @name` / `PUT N* @name` / `PUT >N* @name` — register pastes across sections and tool calls
  - `REM` — delete file (combinable with `CUT` for cross-file moves)
  - `MV DEST` — rename/move file after applying edits
  - `[PATH#NEW]` — exclusive creation of a brand-new file (`RENAME_NOREPLACE`)
- **Safety & Atomicity**:
  - Strictly mediated through `oms_sdk::HostCapProxy` (`fs_read`, `fs_write`, `fs_remove`, `fs_rename`) — never accesses the host filesystem directly.
  - Multi-file staging: parses, validates tags, resolves blocks/clipboard, checks boundary echoes and seen-line provenance, and applies all sections in memory before committing a single byte to the broker.
  - Compares each file with the checked version right before it changes it, and undoes the earlier steps if one fails.
  - Preserves original UTF-8 BOM and `LF` vs `CRLF` line endings.
  - Bounded LRU `EditStore` with stale-tag anchor relocation hints, seen-line provenance guard, transactional clipboard registers, and no-op loop guard (`NOOP_HARD_LIMIT = 3`).
  - Limits: 4 MiB per file, 64 MiB of files and pastes per patch, and 64 named registers with 16 MiB per session. Long summaries are cut with a notice.
