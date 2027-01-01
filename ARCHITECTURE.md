# Architecture

Ebira indexes JSONL records into a compact corpus and retains byte locations for
source retrieval. Indexing, search, and session recovery run locally.

## Modules

| Module | Responsibility |
| --- | --- |
| `main.rs` | The command table (help and accepted options), defaults, and dispatch |
| `jsonl.rs` | JSON parsing and scalar field extraction |
| `core.rs` | Event classification, field selection, and turn state |
| `questions.rs` | Native question calls, structured answers, and pending-call state |
| `format.rs` | Corpus record encoding and decoding |
| `time.rs` | Timestamps, dates, offsets, and `--from`/`--to` ranges |
| `json.rs` | The JSON writer every command's result goes through |
| `corpus.rs` | Source discovery, indexing, checkpoints, and generated files |
| `logfile.rs` | A log's bytes: a JSONL file, or the JSONL a `.jsonl.zst` file holds |
| `zstd.rs` | Zstandard decompression (RFC 8878), without a dependency |
| `imports.rs` | Managed JSONL imports and provenance records |
| `private_fs.rs` | Private creation modes for corpus directories, files, and managed copies |
| `search.rs` | Literal search, timeline reads, raw scans, and context reads |
| `context_text.rs` | Readable original records, using the corpus's sender and native-answer classification |
| `resume.rs` | Current-turn recovery and the brief recovery view |
| `said.rs` | The person's own messages, by session, project, agent, or topic |
| `turns.rs` | The agent's words around the person's messages, for `said --context` |
| `sessions.rs` | The conversations: each session's span, places, counts, and first and last messages |
| `follow.rs` | Waiting for the next message in another agent's transcript, by sender |
| `commits.rs` | Commit-name extraction and Git resolution |

The core module receives parsed values and returns state. Filesystem access,
process execution, JSON parsing, and output formatting remain in the surrounding
modules.

## Storage

Everything a corpus needs lives in its directory, the `--corpus` path:

- `ebira.lock`: the lock that orders writers and readers
- `sources.tsv`, `source-inputs.tsv`, `source-availability.tsv`, `timeline.tsv`:
  the catalog, the registered sources, their availability, and the date map
- `segments/*.corpus`: the projected events
- `managed-imports.tsv` and `managed-imports/<import-id>/{files.tsv,jsonl/**}`:
  copies of imported logs and their provenance

The managed imports are durable: they are the only copy of logs whose originals
are gone. Everything else is generated from the logs and the imports, carries
the storage format version, and is rebuilt by `ebira sync` when the format or
the reading rules change. Paths to managed files are relative to the corpus
directory, so the directory can be moved as a whole.

On Unix, new corpus directories are created with mode `0700` and new files
with mode `0600`, including temporary files, catalogs, the lock, and managed
JSONL copies. These modes apply at creation, before data is written; the
process umask can restrict them further. Managed copies do not inherit the
original log's permissions. Existing entries keep their permissions, so an
older corpus needs its permissions tightened separately. Windows retains its
existing filesystem behavior.

### Events

A segment holds events, each an `@ebira` header line of tab-separated
`key=value` fields followed by a body of `body_len` bytes and a newline. The
header names the source reference, session, turn, kind, sender, channel, and
whether the projection cut a value (`cut=1`). Format 9 also stores FNV-1a
fingerprints for the complete source line and the prefix through that line.
These detect accidental changes. The body is a list of fields, each
`path\tlen\tvalue\n` with `len` the byte length of the value, so any value,
newlines included, reads back exactly (`format::push_field`, `format::body_fields`).

## Indexing

`ebira sync` reads the registered sources plus any `--source`. When no corpus
exists and no source is named, it registers the existing `sessions` and
`archived_sessions` directories under `$CODEX_HOME` (default `~/.codex`).
`--rebuild` builds the projection again. With `--source` the given sources
replace the external inputs, keeping managed copies. A format or rules upgrade retires a registered
root only if all its known logs came from unsupported apps. Empty and mixed
roots stay registered. Explicit inputs and managed imports are added afterward.
If no inputs remain, sync requests an explicit source. The upgraded catalog
is published after the timeline and input list so a retry after interruption
applies the same exclusions. Readers require current rules. `status` can
report outdated rules if the catalog format is readable.

The logs are the source of truth. The catalog header records the storage format
(`v=`), the date offset (`tz=`), and the reading rules (`rules=`) the corpus was
made under. Formats 7 and 8 have known row layouts and can be migrated. Unknown
headers stop the sync before any input paths are taken from the table. A format
upgrade or rules change rebuilds the corpus in full and names the
`rebuild_cause`. The rules version changes with any change
to what a sync writes for the same logs, and a test of `core.rs` fingerprints the
classification and the dates of representative records so that such a change
cannot go unversioned. An incremental sync keeps the corpus's date offset.

Each source file goes through these operations:

```text
source path
  -> JSONL bytes (decompressed for `.jsonl.zst`)
  -> source kind (a `.codex` directory, else the first records)
  -> source origin (opening session_meta record for Codex)
  -> JSONL record reader
  -> scalar field extraction
  -> event kind and sender
  -> event and turn state
  -> corpus segment, catalog, and timeline entries
```

The source catalog stores a checkpoint, a fingerprint of the committed JSONL
bytes and the total size of the projected segments for each file. Before
appending, sync reads the committed prefix as a byte stream to verify it is
unchanged. Only the new records need JSON parsing. A truncated segment
triggers a rebuild even when the log itself is unchanged. An incomplete final line remains pending for
the next sync. The checkpoint includes the working directory in effect, so an
appended record without its own `cwd` inherits the thread's, as Codex records
after `session_meta` and `turn_context` do. A file that changed other than by
appending is projected again. A file that is gone is dropped; one under a
directory that could not be listed keeps its projection and is reported as
unreadable.

Codex compresses the rollouts of older threads with Zstandard (`.jsonl.zst`). A
compressed log is read as the JSONL it holds, by `logfile.rs` and `zstd.rs`:

- Its offsets, sizes, and checkpoints count the JSONL's bytes, and its source id
  is made from its path without `.zst`. A log Codex compresses keeps its source
  id, and its references read the same records once a sync has read it again.
- It is replaced, never appended to, and the size of its JSONL is known only by
  reading it, so it is the log the corpus read while its file identity and
  modification time are unchanged; otherwise it is read again from its start.
- While `x.jsonl` and `x.jsonl.zst` are both there, `x.jsonl` is read: the
  compressed copy may still be being written.
- Data that cannot be decompressed ends the read of that log alone. The records
  before it are kept, and the log's disposition is `source_undecodable`.

A compressed log is read from its start: reaching a later offset decompresses
everything before it.

A moved log keeps its source id. When the original path disappears, Ebira checks
whether it can match the log to a new file. Both must have been written
by the same agent and have the same file name. The fingerprint of all previously
indexed bytes must match. The new file is then read in full under the old id,
with the disposition `source_moved`. A copy beside its original, or a different
log with the same name, is a log of its own.

So a source id is the one the catalog gives a log's path, and a log new to the
corpus gets its path's, unless another log holds that one: a moved log keeps the
id of the path it left, so a log that later turns up at that path is another log,
and it gets an id no log holds. A rebuild reads every log again but keeps the ids
of the catalog it replaces; a catalog in a storage format the build cannot read
leaves each log its path's id.

Pending native question calls are also checkpointed, so an answer appended after
a sync can still be matched to its question. Replaying a file reconstructs these
associations from its records; replacing a file discards its old associations.

## Concurrency

`sync`, `import`, and `timeline --rebuild` hold the lock file `ebira.lock` in the
corpus directory exclusively; the commands that read the corpus hold it shared,
and check that the corpus is current only once they hold it
(`corpus::read_lock`), since a corpus in the middle of a rebuild can look
missing or outdated. A finished file takes the place of the one before it in one
rename (`corpus::replace_file`), so its name never stands empty. Two writers
never interleave their catalog, registry, or segment updates, and a reader never
sees a sync half done. The lock is released when the process ends, also
abnormally.

`follow` holds the lock only while it reads the catalog, and reads the
transcript itself while it waits. It reads with the reader a sync uses
(`corpus::LogReader`), starting from the checkpoint the catalog holds for that
transcript while the transcript is still the file the corpus read, and from its
start otherwise. Its messages carry the sender, channel, timestamp, and byte
range the corpus gives the same records. Before it reads on from a cursor, it
reads the person's messages in the last lines before it, so a message written as
two records is returned once even when an earlier call returned the first. A
compressed transcript is read once, without waiting: nothing more is written to
it.

## Senders

Ebira classifies a source as a Codex thread, a child thread
(`parent_thread_id` or a `subagent` source), an execution started by
`codex exec`, or generic JSONL. Each record then gets a sender and channel
(`via`) from its own markers.

- Structured answers to Codex's
  `request_user_input` are the person's messages (`via: question_reply`). Each
  answer must match a native question call and one of its declared questions.
  The projection keeps the answer text in full, without the agent's question or
  the tool's generated explanation. Ordinary, unmatched, cancelled, and failed
  tool results retain their normal classification. The source reference still
  points to the complete original record.
- Codex user messages: child and `codex exec` threads carry another agent's
  prompts. In other threads, context blocks the app injects
  (`environment_context`, `codex_internal_context`, `heartbeat`,
  `external_codex_apps_open_page`, and similar) are system text, relayed agent
  messages are agent text, and the rest, with `<in-app-browser-context>`
  removed, is the person's. Messages in turns named `external-import-turn-*`
  are copies of another agent's conversation.
- Codex wraps a message that came with something: sections under `# `
  headings on the files attached or pasted, the response text annotated, or the
  browser tabs open, then the message under `## My request:`. Of such a
  message, the person's words are what follows that heading, after the start of
  each text they pasted, which is all Codex keeps of it in the log (the rest is
  in a file). A wrapped message is the person's even when no words are left, as
  when they sent only files. The tags Codex writes around an attached image
  (`<image name=… path=…>`, `</image>`) are items of their own and are dropped;
  the image is counted.
- `resume` counts each `compacted` record once. A nonempty `message`
  makes the record a summary. An empty one marks a boundary.
- A record's type comes from fixed paths (`/payload/type`, an envelope's
  `type`, then the top-level `/type`), never from a `type` nested deeper.
- Logs under `.codex` are recognized by their path. For other paths, the
  first complete records determine whether the source is `codex` or `other`.
  This classification is part of the source id. Model reasoning stays in
  the original records.

A person's message is projected as its text only, length-delimited so that
multi-line text reads back exactly, with images counted rather than stored. The
text is kept as sent; where an injected block opened or closed it, the whitespace
around the cut goes with the block. An image-only message also counts as the person's.
Only a person's message (or a record in a format without sender markers) opens
a turn, so notifications, injected context, and summaries stay inside the
person's turn.

Source replacement, truncation, and changes observed during a sync receive
separate dispositions. `--rebuild-source` reads again the logs at a path, one log
or every log under a directory; a path that names none of the logs the sync reads
is an error.

Temporary catalogs and input lists never supply registrations to readers.
A pending catalog blocks reads until sync finishes. With no committed catalog,
an interrupted sync requires explicit source paths. Sync publishes the
normalized catalog after the timeline and input list. Cleanup is scoped to
the previous and current sources. Unregistered files in the old storage
directory are left alone.

## Managed imports

`ebira import` copies `.jsonl` and `.jsonl.zst` files, compressed ones as they
are, into the managed store and writes two registries:

- The top-level registry records the import ID, provenance, label, source
  computer, original path, import time, and managed directory.
- The per-import registry records each source path, relative managed path, size,
  and modification time.

Every sync includes all registered managed imports, and `ebira status` lists
them. Inventory checks relative paths and lengths against the per-import file
list. A partial copy stops sync before any projections change. A missing root
remains registered and is reported as unavailable.

## Source references

Each projected event contains a `SourceRef` with a source ID, byte offset, and
byte length. `ebira context` uses this location to read the corresponding JSONL
record. Managed imports resolve to the copied JSONL.

A record is read from its log only while the log is the file the corpus read
(`corpus::open_log`, by the freshness test below). Raw search and brief recovery verify
the indexed prefix when a log has grown. Context verifies the prefix through
the selected records so a later edit does not invalidate earlier references. For a log replaced or rewritten since the sync,
`context` returns `source_changed_since_projection` and no bytes, a raw search
counts the log unreachable, `resume --brief` quotes no reply from it, and
`follow` reads it from its start; the next sync reads it again.

## Scope and freshness

A read covers one scope, resolved by `corpus::scope`: the source named by
`--source-id`, the sources of a `--session`, or all of them. A command reads the
segments of its scope and reports the coverage of the same sources.

What the logs of a scope hold that the corpus has not read is judged by one test,
`corpus::freshness`, the one a sync makes before it reads a log again. A log is
`current` when it is the file the corpus read, unchanged; `behind` when it has
grown, by the bytes after what was read; `rewritten` when it was replaced,
shortened, or changed in place, in which case all of it is read again; and
`unreachable` when it cannot be read. A compressed log is never `behind`.
`search`, `history`, `timeline`, and `said` report the stale sources and
unscanned bytes of their scope; `resume` reports its transcript's freshness and
whether to sync first. A transcript still being written is `behind` until the
next sync.

## Search

Projection search compares a literal query with the values of the selected
corpus fields, never with the paths and lengths that frame them in a body, and a
match names its field and quotes that value around it. `commits` reads names
from the same values, and timeline listings quote the start of them. Tool output
is shortened to `sync --tool-output-chars` characters (default 300).

Raw search uses corpus entries to select records, then compares the query with
the original JSONL bytes. The result reports unavailable sources, unreadable
records, source growth, and the observed time boundary.

Matches are chronological, or newest first with `--order desc`. Filters are
applied to source, session, working directory, role, event kind, sender, and
time range. ASCII case folding is optional.

Several queries share one pass over the corpus (`--query` given more than once to
`search` or `said`): each record is read once and compared with every query, and
each query gets the matches, counts, facets, and page a search for it alone
would give. A sender filter is checked on the header's `sender` field, read from
the end of the header line, before the rest is parsed; most events are another
sender's.

The person's messages have one definition, in `core.rs`, which `said`,
`resume`, and `follow` share: records whose sender is the person, listed once
when the same text was stored twice with the same timestamp in one session
(`core::SeenMessages`). Imported copies (`via: imported`) are counted but listed
only when requested. A message is read whole, however long, and in whatever
shape the log writes it; `follow` keeps no list of shapes of its own for them.
Native question replies include the call identity when checking for duplicates,
so separate questions with identical answers at the same timestamp remain distinct.
`said` reads only
such events; a session scope reads the segments of the session's sources, and
the other filters apply to event headers.

`said --context` reads, after the page's messages are known, the logs that hold
them once more (`turns.rs`), each only up to the end of the turn of its last
message on the page: the agent's last reply before each message, and the agent's
replies in the turn it opened, up to the person's next message. A reply is the
visible text of a Codex assistant record (`output_text` blocks and
`agent_message` events), without thinking, tool calls,
or the memory citations Codex appends. A message Codex wrote twice at the same
time, as an item and as an event, is one message; its second copy does not end
the turn, and a reply written twice is counted once.

`corpus::session_sources` resolves `--session` to all sources whose records
declare that session, including child threads that record the parent session
id. A unique file name carrying the session id identifies the main transcript.
`said` reads all sources for the session.
`resume` and `follow` read the main transcript. `follow` looks for a file named by
the session under the registered source roots only when the corpus has not read
the session yet.

## Sessions

`sessions` lists the conversations, one entry for each session id the records
carry. A moved log stays in its session. Each entry gives the span of the session's records,
the places it worked (its working directories as paths, without those inside
another one listed), the person's messages counted as `said` counts them, the
agent's records, compactions, logs, and the first and last of the person's
messages with their references. A session in which the person wrote nothing, such
as a thread `codex exec` started, is left out unless `--all` is given, and the
result says how many were left out. The segments are read on several threads and
joined in file order, so the counts are those of a reading in order.

## Timeline and dates

`timeline.tsv` stores date runs, event counts, session counts, kind counts, and
record locations. The corpus header records a fixed timezone offset. A build from
scratch uses `EBIRA_TZ_OFFSET`. Reads and incremental syncs use the saved offset.
Rebuilds keep it unless explicitly overridden. A time bound inside a day
causes the map to recount that day's matching records.

Time has one reading, in `time.rs`, used for dates, ordering, and ranges alike. A
timestamp names an instant; one written without a zone is local time at the corpus
offset. A record whose timestamp cannot be read is `undated`: it is outside every
date and every bounded range, and it sorts after the dated records. A `--from` or
`--to` written as a date is that whole local day; one written as a time is that
instant. A bound that cannot be read is an error, and so is an `EBIRA_TZ_OFFSET`
that is not an offset.

Text views show times at the corpus offset and name the zone (for example
`UTC+09:00`) in the first line or with each record. JSON keeps the original
`timestamp` and adds `local_time` at the corpus offset in lists of records.

## Turn recovery

Turn state is tracked per session because records from multiple sessions can be
interleaved. Inferred turn identifiers use the byte offset of the record that
opened the turn, which keeps them stable across rebuilds.

Resume output reports the observed source boundary, current turn state,
retention counts, truncation flags, and the next read position. A session id
resumes its main transcript; without one, a single source of the session, and
otherwise the candidates are listed. Every segment of the source is read, whether it was named by session or
by source id, so both give the same result. The scan also keeps the person's
latest messages, the latest replies and tool calls across turns, and the
compaction count; `--brief` prints only those, reading reply text and tool
inputs from the original records.

## Commit lookup

The `commits` command extracts hexadecimal names, seven to forty digits with at
least one letter, from the values of projected records. Git lists the commits
its refs and reflogs reach once, and a name resolves when it starts exactly one
of them; asking Git about each name took minutes for a large corpus when the
repository was on a slow file system. The result lists each commit with the
earliest records that mention it.

## Output

Commands write one JSON object to standard output through `json.rs`.
`help` and `--version` print plain text. The `said`, `sessions`, `search`, and
`context` commands also support `--format text`.
`disposition` identifies the command result. Errors use `disposition: "error"`
with a `reason` field and exit with status 1; a request that cannot be served,
such as a date-map filter that needs `--date`, is an error too. A
`next_actions` entry names a command and its options without the leading
dashes, for example `{"action":"sync","request":{"corpus":...}}`.
The action is a CLI subcommand. Convert underscores in request keys to hyphens
(`source_id` becomes `--source-id`), pass true booleans as flags, and omit false
and null values. Each request includes the selected corpus. A search of the
original records uses `search` or `history` with `raw: true`.

If the standard output reader closes the pipe, the command exits quietly with
status 0. Other command and output errors retain status 1.

The same things look the same in every result. A value that is not there is
`null`, never `""`; text is written as it is, empty or not. A record is named by
one `source_ref`, `{source_id, source_path, line, byte_start, byte_len}`, whose
`line` is `null` only for a byte range not known to start a record. Orders are
`asc` or `desc`. A paged result always carries `truncated` and `next_offset`,
`null` on the last page. A corpus body is shown as its `fields`, each a `path`
and a `value`, never in the encoding the corpus stores it in.

Counts and limits describe the current command. Corpus byte totals describe the
current generated projection.
