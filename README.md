# Ebira

Ebira searches Codex conversation logs. Use it to find what
you said, recover a session after context compaction, and read the original
record behind a result.

Ebira builds a local search index called a corpus from your JSONL logs.
Indexing, search, and session recovery work offline. Ebira does not send
conversation records to a remote service.

## Install and index

To build v0.6.0 from its source directory, use Rust 1.89 or later.

```sh
cargo install --locked --offline --path .
ebira sync
```

[Ebira v0.6.0](https://github.com/burutofosu/ebira/releases/tag/v0.6.0)
provides Linux x86-64 and Windows x86-64 binaries and `SHA256SUMS.txt`.
Extract the archive and put `ebira` or `ebira.exe` on `PATH`. Check that
`ebira --version` prints `ebira 0.6.0`. The binaries are unsigned, so Windows
Smart App Control may block them.

To update, install a newer release the same way, adding `--force`. The changes
are listed in [CHANGELOG.md](CHANGELOG.md).

The first sync finds transcripts in `~/.codex/sessions` and
`~/.codex/archived_sessions`, or under `CODEX_HOME` if you set it. Run
`ebira sync` again to pick up recent work.

**Upgrading an existing index** — Run `ebira sync` before searching. Ebira
0.6.0 uses format 9. It rebuilds formats 7 and 8 from the
original logs and preserves the saved date offset and per-log preview limits
where available. Use `EBIRA_TZ_OFFSET` on a rebuild or `--tool-output-chars`
on a sync to change them.

Use a dedicated directory for each index. An unrecognized catalog stops the
sync. If an initial sync was interrupted before its catalog was committed,
repeat the command with the intended `--source` paths. A later failed sync
does not add its temporary inputs to the committed list. To start fresh, use
a new empty directory with `--corpus`.

An upgrade drops registrations that held only logs from unsupported apps.
Original files stay on disk. Mixed directories and managed imports remain
searchable, with unrecognized JSONL listed as `other`. If no sources remain,
choose them with `ebira sync --source <path>`. Running
`sync --rebuild --source <path>` replaces the external inputs and keeps managed copies.

Codex compresses the logs of older threads with Zstandard (`.jsonl.zst`). Ebira
reads them as the JSONL they hold, under the same source ids and byte offsets, so
a reference made before a log was compressed still reads its record. A log an app
moves to another folder keeps its source id the same way, once Ebira has checked
that it holds the records it held before.

## Use

```sh
# Your messages, newest first
ebira said --format text

# Each with the end of the agent's reply before it and the agent's last reply after it
ebira said --context --format text

# The conversations in a project: when each ran, how much you said, how it began
ebira sessions --cwd <project-path-part> --format text

# Recover a session's latest messages, replies, and tool calls
ebira resume --session <session-id> --brief

# Find a phrase in messages you sent
ebira search --query "retry budget" --sender human

# Search all projected records
ebira search --query "retry budget"

# Several phrases in one pass over the corpus, each listed apart
ebira said --query "retry budget" --query "backoff" --format text

# Several date maps in one scan
ebira history --query "terminal disappeared" --query "terminal not found"
```

Copy a session ID from `said` or a search result. Inside a Codex session,
`CODEX_THREAD_ID` holds the running thread's ID.

`said` separates your messages from agent prompts, notifications, tool results,
and summaries. Filter it with `--session <id>`, `--cwd <project-path-part>`,
or `--query <text>`. Use `--limit` and `--offset` to page through results.
A short reply means nothing by itself: "go with that" agreed to something the
agent had just proposed. `--context` shows under each message the last 200
characters of the agent's reply before it and the agent's last reply in the turn
it opened, cut to 240 characters around its middle, with how many replies the
turn held and a `source_ref` for reading each whole; tool calls and thinking are
not replies. Your message gets priority within `--max-chars`. Replies use
the remaining space.

Search matches literal text. Add `--ignore-case` for ASCII case-insensitive
matching or `--from` and `--to` for dates. The corpus keeps selected fields
and shortened tool output. A raw search (`--raw`) can also find original
attachment data omitted from the index.

To read a result's original record and its neighbours, copy the values from
its `source_ref`:

```sh
ebira context --source-id <source_id> --byte-start <byte_start> --byte-len <byte_len> --before 3 --after 3 --format text
```

The text view keeps the sender, timestamp and original byte reference for each
record, omits reasoning and non-message metadata, and reads full tool output from
the original rather than its shortened corpus preview. It needs complete indexed
records. Omit `--format text` (or use `--format json`) for the original raw JSONL,
including metadata or an arbitrary byte range.

If the log has been replaced or rewritten, sync and search again. A log rewritten
in place where the record was is named in the result, to read again with
`ebira sync --rebuild-source <path>`.
Results are JSON by default. Multiple queries work with `said`, `search`, and
`history`; `--raw` takes one query.

`said`, `sessions`, `search`, and `context` also take `--format text`. Text views
show times in the corpus's zone and name it. The zone is the offset set in
`EBIRA_TZ_OFFSET` when the corpus was built, or UTC by default. JSON results
keep each record's original `timestamp`. Lists of records add `local_time` in
the corpus's zone.

Run `ebira help` for all commands and `ebira help <command>` for options.

## Logs in other locations

Add a JSONL file (`.jsonl`, or `.jsonl.zst` compressed) or a directory. It is
remembered for later syncs:

```sh
ebira sync --source /path/to/transcripts
ebira status
```

`status` shows the corpus location and its sources. Use `--corpus <directory>`
on any command, or set `EBIRA_CORPUS`, to select a different corpus.

## Try the example

From a checkout of this repository:

```sh
ebira sync --corpus demo-corpus --source examples/codex-session.jsonl
ebira said --corpus demo-corpus --format text
```

This lists three messages from a made-up session, including retry conditions
that its compaction summary left out.

Excerpt (message text only, newest first):

```text
Now make the retry limit configurable.
Log each retry with its delay.
Add retries to the upload client. Keep the total wait under 30 seconds, and never retry a 4xx response.
```

To check how the retry policy changed, find related phrases in one pass.
Then read the session in order, including later messages that use different
words.

```sh
ebira search --corpus demo-corpus --query "retry" --query "retries" --format text
ebira said --corpus demo-corpus --session 9f1c2a7e-4b1d-4c55-8a3e-2f6b1d0c7a91 --order asc --context --format text
```

## Use with an agent

Copy the individual directories from [skills/codex](skills/codex) into
`~/.agents/skills` as described in the
[Codex skills guide](https://learn.chatgpt.com/docs/build-skills).

- `ebira-recent-recall` recovers the current task after compaction.
- `ebira-full-survey` traces decisions across earlier sessions and cites
  the original records.

The `ebira` executable must be on `PATH`.

## Data and compatibility

Keep the corpus as private as your conversation logs. Keep the original logs
available for source reads and rebuilds; `ebira help import` explains how to
keep managed copies. If only part of a managed copy is present, restore it
before syncing. Check `ebira status` for missing files and incomplete sources.

When a log grows, sync verifies its previously indexed bytes before parsing the
new records. Checking a long, active transcript can therefore take more time.

A compressed log is read from its start, so reading a record near the end of a
large one takes longer: a few seconds for a log that holds a gigabyte of JSONL.

Codex log formats can change and may require an Ebira update.
See [ARCHITECTURE.md](ARCHITECTURE.md) for storage and implementation details.

## License

[Apache-2.0](LICENSE)
