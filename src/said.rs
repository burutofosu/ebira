//! `ebira said`: the person's own messages, verbatim.
//!
//! Codex marks who put each record into the conversation. List the person's messages
//! and answers with their text and source reference, using the same rules as follow.

use crate::core::{human_text_from_body, persons_message, PersonsMessage, SeenMessages, Sender};
use crate::corpus::{self, SourceEntry};
use crate::format::{self, parse_event_header, EventHeader};
use crate::turns::{self, Turn};
use crate::{json, output};
use std::collections::{BTreeMap, HashMap};
use std::fs::File;
use std::io::{self, BufRead, BufReader, Read};
use std::path::Path;
use std::time::Instant;

const IO_BUFFER_SIZE: usize = 1024 * 1024;

/// How much of the agent's words around a message `--context` shows: the end of the agent's
/// reply before it, and the agent's last reply in its turn, cut in the middle.
const BEFORE_CHARS: usize = 200;
const AFTER_CHARS: usize = 240;

/// The agent's words around the messages a page may show, by source id and byte offset.
type Turns = HashMap<(String, u64), Turn>;

#[derive(Clone, Debug, Default)]
pub struct SaidRequest {
    pub session: Option<String>,
    pub source_id: Option<String>,
    /// Case-insensitive substring of the working directory the message was sent in.
    pub cwd: Option<String>,
    /// `codex` or `other`: the app whose log recorded the message.
    pub app: Option<String>,
    /// The texts to look for. Each gets the list a request for it alone would give, from one
    /// pass over the corpus; without any, every message is listed.
    pub queries: Vec<String>,
    pub fold_ascii_case: bool,
    pub from: Option<String>,
    pub to: Option<String>,
    pub range: crate::time::Range,
    pub limit: usize,
    pub offset: u64,
    pub newest_first: bool,
    /// Text budget for one page, in characters. A message longer than the whole budget is
    /// cut and marked `text_truncated`.
    pub max_chars: usize,
    pub text_format: bool,
    pub offset_minutes: i64,
    /// Codex threads can import another agent's conversation; those copies of the person's
    /// messages carry the import time. They are left out unless asked for.
    pub include_imported: bool,
    /// Show each message with the end of the agent's reply before it and the agent's last
    /// reply in its turn. Their characters count toward the page's budget.
    pub context: bool,
}

#[derive(Clone, Debug)]
struct Said {
    instant: Option<i128>,
    header: EventHeader,
    source_path: String,
    /// The catalog classification, `codex` or `other`.
    app: String,
    text: String,
    images: usize,
}

/// The person's messages that hold one query (or all of them, without a query), with the
/// copies and imports left out of the list.
#[derive(Default)]
struct SaidList {
    /// In the order the request asks for.
    messages: Vec<Said>,
    copies: u64,
    imported: u64,
    seen: HashMap<String, SeenMessages>,
}

impl SaidList {
    fn add(&mut self, said: Said, include_imported: bool) {
        let message = persons_message(&said.header.sender, &said.header.via);
        if message == Some(PersonsMessage::Imported) && !include_imported {
            self.imported += 1;
        } else if self
            .seen
            .entry(said.header.session.clone())
            .or_default()
            .first(
                &said.header.timestamp,
                &said.text,
                &said.header.via,
                &said.header.call_id,
            )
        {
            self.messages.push(said);
        } else {
            self.copies += 1;
        }
    }
}

/// What one pass over the corpus found: a list per query (one list without a query), and what
/// the pass read.
struct SaidFound {
    lists: Vec<SaidList>,
    scanned_files: u64,
    scanned_bytes: u64,
    sources_in_scope: u64,
    stale_sources: u64,
    unscanned_bytes: u64,
}

pub fn run(root: &Path, request: &SaidRequest) -> io::Result<()> {
    if request.limit == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "--limit must be at least 1",
        ));
    }
    let started = Instant::now();
    let found = find(root, request)?;
    let turns = if request.context {
        Some(page_turns(root, request, &found)?)
    } else {
        None
    };
    let duration_ms = started.elapsed().as_millis() as u64;
    if request.queries.len() > 1 {
        return if request.text_format {
            output::write(&many_text(request, &found, turns.as_ref()))
        } else {
            output::write_line(&many_json(request, &found, turns.as_ref(), duration_ms))
        };
    }

    let list = &found.lists[0];
    let page = Page::of(list, request, turns.as_ref());
    if request.text_format {
        let mut text = text_header(
            request,
            &page,
            list.copies + list.imported,
            found.stale_sources,
        );
        text.push_str(&text_messages(request, &page));
        return output::write(&text);
    }
    let filters = json::Object::new()
        .optional("session", request.session.as_deref())
        .optional("source_id", request.source_id.as_deref())
        .optional("cwd", request.cwd.as_deref())
        .optional("app", request.app.as_deref())
        .optional("query", request.queries.first().map(String::as_str))
        .optional("from", request.from.as_deref())
        .optional("to", request.to.as_deref())
        .finish();
    let output = json::Object::new()
        .name("disposition", page.disposition())
        .name("mode", "said")
        .name("order", if request.newest_first { "desc" } else { "asc" })
        .raw("applied_filters", &filters)
        .number("total_messages", page.total)
        .number("copies_skipped", list.copies)
        .number("imported_skipped", list.imported)
        .number("returned", page.entries.len() as u64)
        .number("offset", request.offset)
        .boolean("truncated", page.has_more)
        .optional_number("next_offset", page.has_more.then_some(page.next_offset))
        .number("max_chars", request.max_chars as u64)
        .number("scanned_files", found.scanned_files)
        .number("scanned_bytes", found.scanned_bytes)
        .number("sources_in_scope", found.sources_in_scope)
        .number("stale_sources", found.stale_sources)
        .number("unscanned_source_bytes", found.unscanned_bytes)
        .number("duration_ms", duration_ms)
        .raw("messages", &page.messages_json(request))
        .finish();
    output::write_line(&output)
}

/// The agent's words around every message that a page of the request could show: at most
/// `limit` from its offset, in each list.
fn page_turns(root: &Path, request: &SaidRequest, found: &SaidFound) -> io::Result<Turns> {
    let start = usize::try_from(request.offset).unwrap_or(usize::MAX);
    let named: Vec<(String, u64)> = found
        .lists
        .iter()
        .flat_map(|list| list.messages.iter().skip(start).take(request.limit))
        .map(|said| (said.header.source_id.clone(), said.header.byte_start))
        .collect();
    turns::read(root, &named)
}

/// The person's messages for each of the request's queries, from one pass over the corpus.
fn find(root: &Path, request: &SaidRequest) -> io::Result<SaidFound> {
    let catalog = corpus::source_catalog(root)?;
    let mut scope = corpus::scope(
        &catalog,
        request.source_id.as_deref(),
        request.session.as_deref(),
    );
    if let Some(app) = request.app.as_deref() {
        scope.sources.retain(|entry| entry.app == app);
        scope.whole = false;
    }
    let files = scope.files(root)?;
    let queries = request
        .queries
        .iter()
        .map(|query| fold(query, request.fold_ascii_case))
        .collect::<Vec<_>>();
    let mut lists = (0..queries.len().max(1))
        .map(|_| SaidList::default())
        .collect::<Vec<_>>();
    let mut scanned_bytes = 0u64;
    for path in &files {
        scanned_bytes = scanned_bytes.saturating_add(path.metadata().map(|m| m.len()).unwrap_or(0));
        scan_file(path, &catalog, request, &queries, &mut |said, matched| {
            if let Some((last, rest)) = matched.split_last() {
                for &index in rest {
                    lists[index].add(said.clone(), request.include_imported);
                }
                lists[*last].add(said, request.include_imported);
            }
        })?;
    }
    for list in &mut lists {
        list.messages.sort_by(|left, right| {
            // Missing or malformed timestamps belong at the end in either order.
            if left.instant.is_none() != right.instant.is_none() {
                return left.instant.is_none().cmp(&right.instant.is_none());
            }
            let ordering = left
                .instant
                .cmp(&right.instant)
                .then_with(|| left.header.timestamp.cmp(&right.header.timestamp))
                .then_with(|| left.header.source_id.cmp(&right.header.source_id))
                .then_with(|| left.header.event_index.cmp(&right.header.event_index));
            if request.newest_first {
                ordering.reverse()
            } else {
                ordering
            }
        });
    }
    let staleness = corpus::Staleness::of(scope.sources.iter().copied());
    Ok(SaidFound {
        lists,
        scanned_files: files.len() as u64,
        scanned_bytes,
        sources_in_scope: scope.sources.len() as u64,
        stale_sources: staleness.stale_sources,
        unscanned_bytes: staleness.unscanned_source_bytes,
    })
}

/// One message on a page: the text shown, whether it was cut, and, with `--context`, the
/// agent's words around it as shown.
struct Entry<'a> {
    said: &'a Said,
    text: String,
    cut: bool,
    context: Option<Shown<'a>>,
}

/// The agent's words around a message, as `--context` shows them.
struct Shown<'a> {
    before: Option<(&'a turns::Reply, String)>,
    after: Option<(&'a turns::Reply, String, usize)>,
}

impl<'a> Shown<'a> {
    fn of(turns: &'a Turns, said: &Said) -> Shown<'a> {
        let turn = turns.get(&(said.header.source_id.clone(), said.header.byte_start));
        Shown {
            before: turn
                .and_then(|turn| turn.before.as_ref())
                .map(|reply| (reply, turns::tail(&reply.text, BEFORE_CHARS))),
            after: turn.and_then(|turn| {
                turn.after.as_ref().map(|reply| {
                    (
                        reply,
                        turns::middle(&reply.text, AFTER_CHARS),
                        turn.reply_count,
                    )
                })
            }),
        }
    }

    fn lengths(&self) -> (usize, usize) {
        (
            self.before
                .as_ref()
                .map_or(0, |(_, text)| text.chars().count()),
            self.after
                .as_ref()
                .map_or(0, |(_, text, _)| text.chars().count()),
        )
    }

    /// Share the space left by the person's message between the two replies,
    /// keeping the end of the question and the start of the answer.
    fn fit(&mut self, room: usize) {
        let (before, after) = self.lengths();
        let keep = before.min((room / 2).max(room.saturating_sub(after)));
        if keep == 0 {
            self.before = None;
        } else if let Some((_, text)) = &mut self.before {
            *text = text.chars().skip(before - keep).collect();
        }
        if room == keep {
            self.after = None;
        } else if let Some((_, text, _)) = &mut self.after {
            *text = text.chars().take(room - keep).collect();
        }
    }
}

/// One page of a list: the messages from the request's offset, within its limit and its
/// character budget, each with the text shown and whether it was cut; with `--context`, the
/// agent's words around each count toward the budget too.
struct Page<'a> {
    entries: Vec<Entry<'a>>,
    total: u64,
    next_offset: u64,
    has_more: bool,
}

impl<'a> Page<'a> {
    fn of(list: &'a SaidList, request: &SaidRequest, turns: Option<&'a Turns>) -> Page<'a> {
        let total = list.messages.len() as u64;
        let start = usize::try_from(request.offset)
            .unwrap_or(usize::MAX)
            .min(list.messages.len());
        let mut budget = request.max_chars;
        let mut entries = Vec::new();
        for said in &list.messages[start..] {
            if entries.len() == request.limit {
                break;
            }
            let mut context = turns.map(|turns| Shown::of(turns, said));
            let (before, after) = context.as_ref().map(Shown::lengths).unwrap_or_default();
            let chars = said.text.chars().count();
            let length = chars + before + after;
            if length > budget {
                if !entries.is_empty() {
                    break;
                }
                if let Some(shown) = &mut context {
                    shown.fit(budget.saturating_sub(chars));
                }
            }
            let cut = chars > budget;
            let text = if cut {
                said.text.chars().take(budget).collect()
            } else {
                said.text.clone()
            };
            budget = budget.saturating_sub(length);
            entries.push(Entry {
                said,
                text,
                cut,
                context,
            });
        }
        let next_offset = request.offset.saturating_add(entries.len() as u64);
        Page {
            has_more: next_offset < total,
            entries,
            total,
            next_offset,
        }
    }

    fn disposition(&self) -> &'static str {
        if self.total == 0 {
            "no_human_messages"
        } else if self.has_more {
            "result_page_truncated"
        } else {
            "ready"
        }
    }

    fn messages_json(&self, request: &SaidRequest) -> String {
        json::array(
            self.entries
                .iter()
                .map(|entry| message_json(entry, request.offset_minutes)),
        )
    }
}

/// The result of several queries: what the pass read once, then one entry per query with the
/// page a request for it alone would give.
fn many_json(
    request: &SaidRequest,
    found: &SaidFound,
    turns: Option<&Turns>,
    duration_ms: u64,
) -> String {
    let filters = json::Object::new()
        .optional("session", request.session.as_deref())
        .optional("source_id", request.source_id.as_deref())
        .optional("cwd", request.cwd.as_deref())
        .optional("app", request.app.as_deref())
        .optional("from", request.from.as_deref())
        .optional("to", request.to.as_deref())
        .finish();
    let pages = found
        .lists
        .iter()
        .map(|list| Page::of(list, request, turns))
        .collect::<Vec<_>>();
    let results = request
        .queries
        .iter()
        .zip(found.lists.iter().zip(&pages))
        .map(|(query, (list, page))| {
            json::Object::new()
                .text("query", query)
                .name("disposition", page.disposition())
                .number("total_messages", page.total)
                .number("copies_skipped", list.copies)
                .number("imported_skipped", list.imported)
                .number("returned", page.entries.len() as u64)
                .number("offset", request.offset)
                .boolean("truncated", page.has_more)
                .optional_number("next_offset", page.has_more.then_some(page.next_offset))
                .raw("messages", &page.messages_json(request))
                .finish()
        });
    let disposition = if pages.iter().all(|page| page.total == 0) {
        "no_human_messages"
    } else if pages.iter().any(|page| page.has_more) {
        "result_page_truncated"
    } else {
        "ready"
    };
    json::Object::new()
        .name("disposition", disposition)
        .name("mode", "said")
        .name("order", if request.newest_first { "desc" } else { "asc" })
        .raw(
            "queries",
            &json::strings(request.queries.iter().map(String::as_str)),
        )
        .raw("applied_filters", &filters)
        .number("max_chars", request.max_chars as u64)
        .number("scanned_files", found.scanned_files)
        .number("scanned_bytes", found.scanned_bytes)
        .number("sources_in_scope", found.sources_in_scope)
        .number("stale_sources", found.stale_sources)
        .number("unscanned_source_bytes", found.unscanned_bytes)
        .number("duration_ms", duration_ms)
        .raw("results", &json::array(results))
        .finish()
}

fn many_text(request: &SaidRequest, found: &SaidFound, turns: Option<&Turns>) -> String {
    let mut output = format!(
        "# ebira said: {} queries, {}, times in {} (stale sources: {})\n",
        request.queries.len(),
        if request.newest_first {
            "newest first"
        } else {
            "oldest first"
        },
        crate::time::zone(request.offset_minutes),
        found.stale_sources,
    );
    for (query, list) in request.queries.iter().zip(&found.lists) {
        let page = Page::of(list, request, turns);
        output.push_str(&format!(
            "\n## {}: {} of {} messages (copies and imports skipped: {})\n",
            json::string(query),
            page.entries.len(),
            page.total,
            list.copies + list.imported,
        ));
        output.push_str(&text_messages(request, &page));
    }
    output
}

/// Reads one segment file. Each message of the person that passes the filters is handed to
/// `accept` with the positions of the queries (folded already) its text holds; without
/// queries, every such message is handed over, at position 0.
fn scan_file(
    path: &Path,
    catalog: &BTreeMap<String, SourceEntry>,
    request: &SaidRequest,
    queries: &[String],
    accept: &mut dyn FnMut(Said, &[usize]),
) -> io::Result<()> {
    let file = File::open(path)?;
    let mut reader = BufReader::with_capacity(IO_BUFFER_SIZE, file);
    let mut header_line = Vec::new();
    let mut matched = Vec::with_capacity(queries.len().max(1));
    let human = Sender::Human.as_str();
    loop {
        header_line.clear();
        if reader.read_until(b'\n', &mut header_line)? == 0 {
            break;
        }
        // Most events are not the person's: they are passed over without parsing the header.
        if format::header_sender(&header_line) != Some(human.as_bytes()) {
            let body_len = format::header_body_len(&header_line).map_err(|error| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("{}: {}", path.display(), error),
                )
            })?;
            skip(&mut reader, body_len.saturating_add(1))?;
            continue;
        }
        let header = parse_event_header(&header_line).map_err(|error| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("{}: {}", path.display(), error),
            )
        })?;
        let wanted = header.sender == human && header_matches(&header, request);
        if !wanted {
            skip(&mut reader, header.body_len.saturating_add(1))?;
            continue;
        }
        let mut body = vec![0; header.body_len as usize];
        reader.read_exact(&mut body)?;
        skip(&mut reader, 1)?;
        let (text, images) = human_text_from_body(&String::from_utf8_lossy(&body));
        matched.clear();
        if queries.is_empty() {
            matched.push(0);
        } else {
            let folded = fold(&text, request.fold_ascii_case);
            matched.extend(
                queries
                    .iter()
                    .enumerate()
                    .filter(|(_, query)| folded.contains(query.as_str()))
                    .map(|(index, _)| index),
            );
            if matched.is_empty() {
                continue;
            }
        }
        let (source_path, app) = catalog
            .get(&header.source_id)
            .map(|entry| (entry.path.clone(), entry.app.clone()))
            .unwrap_or_default();
        accept(
            Said {
                instant: crate::time::instant(&header.timestamp, request.offset_minutes),
                header,
                source_path,
                app,
                text,
                images,
            },
            &matched,
        );
    }
    Ok(())
}

fn header_matches(header: &EventHeader, request: &SaidRequest) -> bool {
    if let Some(session) = request.session.as_deref() {
        if header.session != session {
            return false;
        }
    }
    if let Some(cwd) = request.cwd.as_deref() {
        if !header
            .cwd
            .to_ascii_lowercase()
            .contains(&cwd.to_ascii_lowercase())
        {
            return false;
        }
    }
    request
        .range
        .contains(&header.timestamp, request.offset_minutes)
}

fn skip<R: Read>(reader: &mut R, length: u64) -> io::Result<()> {
    let mut limited = reader.take(length);
    io::copy(&mut limited, &mut io::sink())?;
    if limited.limit() != 0 {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "corpus body ended before body_len",
        ));
    }
    Ok(())
}

fn fold(value: &str, fold_ascii_case: bool) -> String {
    if fold_ascii_case {
        value.to_ascii_lowercase()
    } else {
        value.to_string()
    }
}

fn local_time(timestamp: &str, offset_minutes: i64) -> String {
    crate::time::shown_minute(timestamp, offset_minutes)
}

fn message_json(entry: &Entry, offset_minutes: i64) -> String {
    let said = entry.said;
    let header = &said.header;
    let mut object = json::Object::new();
    object
        .name("timestamp", &header.timestamp)
        .name("local_time", &local_time(&header.timestamp, offset_minutes))
        .name("app", &said.app)
        .name("via", &header.via)
        .name("session", &header.session)
        .name("cwd", &header.cwd)
        .text("text", &entry.text)
        .number("chars", said.text.chars().count() as u64)
        .boolean("text_truncated", entry.cut)
        .number("images", said.images as u64)
        .raw(
            "source_ref",
            &json::source_ref(
                &header.source_id,
                &said.source_path,
                Some(header.line),
                header.byte_start,
                header.byte_len,
            ),
        );
    if let Some(context) = &entry.context {
        object.raw(
            "context",
            &context_json(context, &said.source_path, offset_minutes),
        );
    }
    object.finish()
}

/// `{"before": ..., "after": ...}`: each the text shown, the reply's whole length, its time
/// and source reference; the reply after also says how many replies the turn held.
fn context_json(context: &Shown, source_path: &str, offset_minutes: i64) -> String {
    let reply = |reply: &turns::Reply, text: &str, count: Option<usize>| {
        let header = &reply.header;
        let mut object = json::Object::new();
        object
            .text("text", text)
            .number("chars", reply.text.chars().count() as u64)
            .name("timestamp", &header.timestamp)
            .name("local_time", &local_time(&header.timestamp, offset_minutes));
        if let Some(count) = count {
            object.number("replies_in_turn", count as u64);
        }
        object
            .raw(
                "source_ref",
                &json::source_ref(
                    &header.source_id,
                    source_path,
                    Some(header.line),
                    header.byte_start,
                    header.byte_len,
                ),
            )
            .finish()
    };
    json::Object::new()
        .raw(
            "before",
            &json::or_null(
                context
                    .before
                    .as_ref()
                    .map(|(before, text)| reply(before, text, None)),
            ),
        )
        .raw(
            "after",
            &json::or_null(
                context
                    .after
                    .as_ref()
                    .map(|(after, text, count)| reply(after, text, Some(*count))),
            ),
        )
        .finish()
}

/// The agent's words around a message, one line each, under it.
fn text_context(context: &Shown, offset_minutes: i64) -> String {
    let mut output = String::new();
    if let Some((reply, text)) = &context.before {
        output.push_str(&format!(
            "  agent before ({}): {}\n",
            local_time(&reply.header.timestamp, offset_minutes),
            text
        ));
    }
    if let Some((reply, text, count)) = &context.after {
        output.push_str(&format!(
            "  agent after ({}, {}): {}\n",
            local_time(&reply.header.timestamp, offset_minutes),
            if *count == 1 {
                "the turn's one reply".to_string()
            } else {
                format!("the last of the turn's {count} replies")
            },
            text
        ));
    }
    output
}

fn text_header(request: &SaidRequest, page: &Page, skipped: u64, stale_sources: u64) -> String {
    format!(
        "# ebira said: {} of {} messages from the person, {}, times in {} (copies and imports skipped: {}, stale sources: {})\n",
        page.entries.len(),
        page.total,
        if request.newest_first {
            "newest first"
        } else {
            "oldest first"
        },
        crate::time::zone(request.offset_minutes),
        skipped,
        stale_sources,
    )
}

fn text_messages(request: &SaidRequest, page: &Page) -> String {
    let mut output = String::new();
    for entry in &page.entries {
        let (said, text, cut) = (entry.said, &entry.text, &entry.cut);
        let header = &said.header;
        output.push_str(&format!(
            "\n[{}] {} {} session={} source-id={} byte={}+{}{}\n{}{}\n",
            local_time(&header.timestamp, request.offset_minutes),
            said.app,
            header.via,
            header.session,
            header.source_id,
            header.byte_start,
            header.byte_len,
            if said.images > 0 {
                format!(" images={}", said.images)
            } else {
                String::new()
            },
            text,
            if *cut {
                format!(
                    "\n…[cut at {} characters; read the rest with: ebira context --source-id {} --byte-start {} --byte-len {}]",
                    text.chars().count(),
                    header.source_id,
                    header.byte_start,
                    header.byte_len
                )
            } else {
                String::new()
            },
        ));
        if let Some(context) = &entry.context {
            output.push_str(&text_context(context, request.offset_minutes));
        }
    }
    if page.has_more {
        output.push_str(&format!("\n# more: --offset {}\n", page.next_offset));
    }
    output
}
