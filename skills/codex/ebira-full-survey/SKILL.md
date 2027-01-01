---
name: ebira-full-survey
description: Research earlier sessions in the Ebira corpus (what the person said, decided, or rejected, what failed, and when) and cite the original JSONL records. For continuing the current task after a compaction, use ebira-recent-recall.
---

# Ebira full survey

Find the relevant records with Ebira, then read the original JSONL around each
one you rely on. Narrow by project, session, date, and literal text; a single
decision does not need the whole corpus.

## Before you start

`ebira` must be on `PATH`; if it is not, say so and stop. Ebira finds its corpus
itself (`EBIRA_CORPUS`, else the platform data directory), and `ebira status`
prints it as `corpus`. Do not test that path from another shell: the WSL build
reports a WSL path (`/home/...`), which PowerShell and Git Bash do not resolve to
the same place.

Run `ebira sync` first when the question includes recent events. If the storage
format or reading rules changed, sync rebuilds the corpus from the logs.

## Find

The person's own statements in Codex, newest first:

```text
ebira said --query <text> [--cwd <project-path-part>] [--from <yyyy-mm-dd>] [--to <yyyy-mm-dd>] [--context] --format text
```

The conversations in a scope, each with its span, places, and first and last
request from the person:

```text
ebira sessions [--cwd <project-path-part>] [--query <text>] [--from <yyyy-mm-dd>] [--to <yyyy-mm-dd>] --format text
```

When a topic came up, and the records that mention it:

```text
ebira history --query <text>
ebira search --query <text> [--sender human] [--cwd <project-path-part>] [--from <yyyy-mm-dd>] [--to <yyyy-mm-dd>] [--order desc] [--format text]
ebira timeline --date <yyyy-mm-dd>
```

Queries match literal text. `--ignore-case` folds ASCII letters only. Use
`--session` or `--source-id` to narrow `said`, `search`, or `history`. For
`search` and `history`, you can also select `--sender` and `--kind`. Page
through the results with `--offset` and the returned `next_offset`. For the date
map in `history`, pass `map.next_date_offset` to `--date-offset` separately.

Text views (`--format text`) give times in the corpus's zone and name it, in
their first line or with each record. JSON keeps each record's `timestamp` as
its log wrote it, most often in UTC, and adds `local_time` in the corpus's zone.

Several texts take one pass over the corpus instead of one each: repeat
`--query` with `said`, `search`, or `history`. Each text gets the list it would get alone,
under `results`; keep `--limit` small so the output stays readable.

For the commits a conversation produced, run `ebira commits --repo <repository>`
and read them with Git.

## Read the original

```text
ebira context --source-id <id> --byte-start <n> --byte-len <n> --before 5 --after 5 --format text
```

The text view omits reasoning and metadata but keeps original source references.
Use `--format json` when you need the complete raw record.

If it reports `source_changed_since_projection`, run the sync it names (`ebira sync`,
or `ebira sync --rebuild-source <path>` for a log rewritten in place) and search again.

## Trace a decision

1. Run `ebira history --query <name>` to find dates and sessions. Repeat
   `--query` for former names, alternate spellings, and translations.
2. Find the person's messages with `ebira said --query <name> --context`.
   Read the surrounding replies to interpret short answers like "go with that".
3. In each relevant session, read later messages even if they use different
   words. Use `ebira said --session <id> --order asc --context --format text`.
   To find other sessions that could change the decision, run
   `ebira sessions --cwd <project-path-part> --from <yyyy-mm-dd>`.
4. Check what actually happened with `ebira search` and, for code changes,
   `ebira commits --repo <repository>`. Inspect the commits and any uncommitted
   changes in the repository.
5. Read each supporting original with `ebira context`. Distinguish a later
   summary of a decision from a new decision.

The records cover the conversation with Codex. Mention any gaps where the
account depends on work in other tools or the contents of images.

## Before calling something absent

- `no_match_in_projection` covers the compact corpus only; check the original
  records with `ebira search --query <text> --raw`.
- Records without a usable time sit in the `undated` bucket, which date filters
  do not reach.
- Compare `returned` with `total_candidates`; read the remaining pages or say
  what was left unread.
- Mention `stale_sources` or `unscanned_source_bytes` when they affect the answer.

## Who wrote a record

| `sender` | Meaning |
| --- | --- |
| `human` | Messages, attachments and question replies from the person |
| `agent` | A prompt in a Codex child or `codex exec` thread, or a relayed agent message |
| `system` | Tool results, notifications, injected context |
| `summary` | A compaction summary |
| `assistant` | The recording agent's replies and tool calls |
| `unknown` | A record in a log format that marks no sender |

`human` means the person sent it; text they quoted or pasted inside it (another
model's opinion, a review, a document) is material they shared, not their
decision. Another agent's words are claims to check, not the person's intent.

## Report

- Separate what the records say, the chronology you derived, and your inference.
- Cite the `source_ref` (source_id, byte_start, byte_len) of each central claim;
  the prefix `codex-` identifies a Codex log.
- Give times in the corpus's zone, as the text views show them, and name the
  zone once.
- State the scope you searched and anything left unread.
