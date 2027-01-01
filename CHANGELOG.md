# Changelog

This history covers Ebira's local commands. Before 1.0, any release may
change a command's output. A change to the corpus storage format or reading
rules makes the next `ebira sync` rebuild the corpus from the original logs.

## 0.6.0 - 2027-01-01

### Breaking changes

- Ebira now reads Codex logs and generic JSONL. The `--app` filter accepts
  `codex` and `other`. The next `ebira sync` rebuilds the corpus from the
  original logs under the new reading rules. Registrations containing only
  logs from unsupported apps are dropped. Original files, mixed directories
  and managed imports are preserved.
- Ebira now works entirely on local logs. Remote question answering, key
  setup and usage tracking have been removed. Existing credentials and
  usage files are left on disk. To review past decisions, find
  your messages with `ebira said --context`, search for related records
  with `ebira search`, and read the originals with `ebira context`.

### Reliability

- Format 9 checks the committed prefix before appending and rebuilds truncated
  projections. Original-record views check that the bytes still match the
  indexed record and its inherited metadata.
- Sync recognizes earlier catalogs, ignores uncommitted registrations and
  preserves unrelated files. It reports damaged archives and incomplete
  managed copies. Equivalent file paths are indexed once.
- Session and turn boundaries now apply to message copies, question replies,
  compacted history and live follow. Context respects the page character
  budget. Time bounds also apply to the first and last days of a date map.

## 0.5.1 - 2026-10-20

Version numbers now advance the patch component for routine releases and
the minor component for large changes. The corpus format and reading rules
stayed the same.

## 0.5.0 - 2026-10-20

### Added

- `said --context` shows the end of the agent's preceding reply and the
  last reply in the turn each message opened. Each reply has a `source_ref`
  for reading it in full. Ebira omits tool calls, reasoning, and Codex
  memory citations and counts duplicate messages and replies once.
- The Codex skills now recommend reading short replies with `--context`.

## 0.4.0 - 2026-10-20

The corpus format and reading rules stayed the same as in 0.3.1.

## 0.3.1 - 2026-10-19

### Changed

- Reading rules version 8 triggered a corpus rebuild on the next `ebira sync`,
  preserving source ids.

## 0.3.0 - 2026-10-19

The corpus format and reading rules stayed the same as in 0.2.1.

## 0.2.1 - 2026-10-18

Found in an outside review of 0.2.0.

### Fixed

- When a log grows after a sync, `context` checks the referenced record for
  changes. If it detects a rewrite, it recommends `sync --rebuild-source`.
  A sync rereads the whole log if the original first or last record is gone.

## 0.2.0 - 2026-10-18

### Added

- `ebira sessions` lists when each conversation ran, where it took place,
  how much the person said, and the first and last messages.
- `said` and `search` take `--query` more than once and search for every text in
  one pass over the corpus. `search` and `history` take `--cwd`.
- `search --format text`, and `local_time` in the lists of records.

### Changed

- Text views give times in the corpus's zone (`EBIRA_TZ_OFFSET` when the corpus
  was built, else UTC) and name it.
- Of a message Codex wraps with attachments, browser tabs, or annotations, only
  the person's own words count as theirs. Ebira leaves out image tags and
  the apps page's state.

### Fixed

- Codex logs compressed with Zstandard (`.jsonl.zst`) are read, under the source
  ids and byte offsets they had as `.jsonl`. Earlier versions treated them as
  removed.
- A log an app moves to another folder keeps its source id, so references made
  before the move still read.
- A Codex thread's imported copy of another conversation no longer reads as the
  thread's own records.
- Answers to an agent's own questions count as the person's messages.

## 0.1.0 - 2026-10-01

The first release included `sync`, `status`, `said`, `resume`, `search`, `history`,
`timeline`, `context`, `follow`, `commits`, and `import`, with agent skills for Codex.
