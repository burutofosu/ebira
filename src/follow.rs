//! Follow one transcript and return the next messages written to it.
//!
//! A Codex agent can watch another thread's transcript directly.
//! The command reads only the raw JSONL of one source, from a byte boundary,
//! and returns complete records that carry a message from the requested sender.
//! It reads them with the corpus's own `LogReader`, from the state the corpus
//! holds at that boundary, so a message has the sender, `via`, timestamp, and
//! byte range the corpus gives the same record.
//!
//! The transcript is named by a registered source id, by a session id (its
//! transcript in the corpus, else a file named by it under the registered
//! source roots, for a session the corpus has not read yet), or by a path.

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::thread::sleep;
use std::time::{Duration, Instant};

use crate::core::{human_text_from_body, persons_message, PersonsMessage, SeenMessages, Sender};
use crate::corpus::{self, LogReader, ReadRecord, SourceEntry};
use crate::jsonl::Field;
use crate::logfile::{self, LogFile};
use crate::{json, output};

pub struct FollowRequest {
    pub source_id: Option<String>,
    pub session: Option<String>,
    pub path: Option<String>,
    pub after_byte: Option<u64>,
    pub seconds: u64,
    /// A sender name, or `any`.
    pub sender: String,
    pub prefix: Option<String>,
    pub limit: usize,
}

struct Message {
    sender: &'static str,
    via: String,
    timestamp: String,
    line: u64,
    byte_start: u64,
    /// The whole line, its newline included, as in a corpus `source_ref`.
    byte_len: u64,
    text: String,
    images: usize,
}

struct Target {
    source_id: String,
    path: PathBuf,
}

pub fn run(root: &Path, request: &FollowRequest) -> io::Result<()> {
    // The corpus is read under its lock, which is released before the wait: a sync is not held
    // up while follow waits for a message.
    let (catalog, inputs) = {
        let _lock = corpus::read_lock(root)?;
        (
            corpus::source_catalog(root)?,
            corpus::registered_sources(root)?,
        )
    };
    let target = resolve_target(&catalog, &inputs, request)?;
    let path = target.path.as_path();
    // A compressed transcript is an archive: nothing more is written to it, so its length is
    // measured once and it is read once.
    let compressed = logfile::is_compressed(path);
    let mut size = transcript_len(path)?;
    let start = request.after_byte.unwrap_or(size).min(size);
    let mut cursor = align_to_line_start(path, start, size)?;
    // At a live tail, return only a boundary we can resume from. If the writer has
    // not finished a record, the next scan must read it again from its first byte.
    if !compressed && cursor == size {
        cursor = complete_prefix(path, size)?;
    }
    let mut seen = seen_before(&catalog, path, cursor, size)?;
    // Made once the transcript holds a complete record, so the agent that writes it is known
    // before any message is classified.
    let mut reader = None;
    let deadline = Instant::now()
        .checked_add(Duration::from_secs(request.seconds))
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "--seconds is too large"))?;
    loop {
        if reader.is_none() {
            reader = corpus::log_reader_at(&catalog, path, cursor)?;
            if let Some((reader, _)) = &reader {
                // The bounded look-back can start after the turn or session marker.
                // The reader at the cursor knows the actual boundary in that case.
                let checkpoint = reader.checkpoint();
                if let Some(active) = checkpoint.active_session {
                    if let Some(last) = checkpoint
                        .reducer
                        .sessions
                        .into_iter()
                        .find(|state| state.session == active)
                    {
                        seen.session = active;
                        seen.turn = last.turn;
                    }
                }
            }
        }
        let (messages, next) = match reader.as_mut() {
            Some((reader, lines)) => scan(path, size, reader, lines, cursor, &mut seen, request)?,
            None => (Vec::new(), cursor),
        };
        if !messages.is_empty() {
            return print_result("received", &target, next, &messages);
        }
        cursor = next;
        if compressed || Instant::now() >= deadline {
            return print_result("waiting", &target, cursor, &messages);
        }
        sleep(Duration::from_millis(500));
        size = transcript_len(path)?;
    }
}

/// The length of a transcript's JSONL: the size of its file, or, compressed, of what it holds.
fn transcript_len(path: &Path) -> io::Result<u64> {
    if logfile::is_compressed(path) {
        io::copy(&mut LogFile::open(path)?, &mut io::sink())
    } else {
        Ok(fs::metadata(path)?.len())
    }
}

/// `--source` wins, then `--source-id` through the catalog, then `--session`:
/// the session's transcript in the corpus (`corpus::session_sources`), else the
/// newest file named by it under the registered source roots.
fn resolve_target(
    catalog: &BTreeMap<String, SourceEntry>,
    inputs: &[String],
    request: &FollowRequest,
) -> io::Result<Target> {
    if let Some(path) = &request.path {
        let path = PathBuf::from(path);
        if !path.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("transcript not found: {}", path.display()),
            ));
        }
        // A transcript the corpus has read keeps its source id, as its references do.
        let canonical = fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
        let source_id = catalog
            .values()
            .find(|entry| Path::new(&entry.path) == canonical)
            .map(|entry| entry.source_id.clone())
            .unwrap_or_default();
        return Ok(Target { source_id, path });
    }
    if let Some(source_id) = &request.source_id {
        let entry = catalog.get(source_id).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!("unknown source id: {}", source_id),
            )
        })?;
        return Ok(Target {
            source_id: entry.source_id.clone(),
            path: PathBuf::from(&entry.path),
        });
    }
    if let Some(session) = &request.session {
        if session.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "--session is empty",
            ));
        }
        if let Some(entry) = corpus::session_sources(catalog, session).main {
            return Ok(Target {
                source_id: entry.source_id.clone(),
                path: PathBuf::from(&entry.path),
            });
        }
        let mut found: Vec<(u64, PathBuf)> = Vec::new();
        for input in inputs {
            collect_session_files(Path::new(input), session, &mut found, 0)?;
        }
        found.sort_by_key(|entry| std::cmp::Reverse(entry.0));
        let Some((_, path)) = found.into_iter().next() else {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("no transcript file named by session {}", session),
            ));
        };
        return Ok(Target {
            source_id: String::new(),
            path,
        });
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidInput,
        "follow needs --session, --source-id or --source",
    ))
}

/// A registered source is a JSONL file or a directory of them: a file is matched by its own
/// name, a directory is searched.
fn collect_session_files(
    path: &Path,
    session: &str,
    found: &mut Vec<(u64, PathBuf)>,
    depth: usize,
) -> io::Result<()> {
    if depth > 8 {
        return Ok(());
    }
    if path.is_file() {
        if names_session(path, session) {
            if let Ok(metadata) = fs::metadata(path) {
                found.push((modified_ms(&metadata), path.to_path_buf()));
            }
        }
        return Ok(());
    }
    let entries = match fs::read_dir(path) {
        Ok(entries) => entries,
        Err(_) => return Ok(()),
    };
    for entry in entries {
        let entry = entry?;
        let child = entry.path();
        if child.is_dir() {
            collect_session_files(&child, session, found, depth + 1)?;
            continue;
        }
        if names_session(&child, session) {
            if let Ok(metadata) = entry.metadata() {
                found.push((modified_ms(&metadata), child));
            }
        }
    }
    Ok(())
}

fn names_session(path: &Path, session: &str) -> bool {
    logfile::is_log(path) && corpus::file_names_session(path, session)
}

fn modified_ms(metadata: &fs::Metadata) -> u64 {
    metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

/// Lines read back from the cursor for the person's messages an earlier call returned, and the
/// most bytes read for them.
const LOOK_BACK_LINES: usize = 16;
const LOOK_BACK_BYTES: u64 = 1024 * 1024;

/// Messages in the last lines before `cursor`. Codex can write one message as two
/// records, an event and a response item, one after the other; when an earlier call returned
/// the first, the second is a copy, and is known as one from these lines.
fn seen_before(
    catalog: &BTreeMap<String, SourceEntry>,
    path: &Path,
    cursor: u64,
    size: u64,
) -> io::Result<Seen> {
    let mut seen = Seen::default();
    if cursor == 0 {
        return Ok(seen);
    }
    // Who sent a record and what it says depend on the record and the log's origin, not on
    // the turns before it, so a reader from the log's start classifies these lines as well.
    let Some((mut reader, _)) = corpus::log_reader_at(catalog, path, 0)? else {
        return Ok(seen);
    };
    let start = start_of_last_lines(path, cursor, size, LOOK_BACK_LINES, LOOK_BACK_BYTES)?;
    let input = BufReader::new(LogFile::open_at(path, start)?);
    let mut bounded = input.take(cursor - start);
    let mut line = Vec::new();
    let mut position = start;
    while let Some(read) = corpus::read_bounded_line(&mut bounded, &mut line)? {
        if !read.complete {
            break;
        }
        let record = reader.read(&line, position, read.oversized);
        position += read.total_len;
        seen.observe(&record);
    }
    Ok(seen)
}

/// Where the last `count` lines before `cursor`, a line start, begin, looking back at most
/// `limit` bytes.
fn start_of_last_lines(
    path: &Path,
    cursor: u64,
    size: u64,
    count: usize,
    limit: u64,
) -> io::Result<u64> {
    let floor = cursor.saturating_sub(limit);
    let mut log = LogFile::open_at(path, floor)?;
    let mut bytes = vec![0; (cursor - floor) as usize];
    log.read_exact(&mut bytes)?;
    let mut newlines = 0;
    for (index, byte) in bytes.iter().enumerate().rev() {
        if *byte == b'\n' {
            newlines += 1;
            if newlines > count {
                return Ok(floor + index as u64 + 1);
            }
        }
    }
    if floor == 0 {
        Ok(0)
    } else {
        align_to_line_start(path, floor, size)
    }
}

/// The last newline may be arbitrarily far back in a large partial record.
fn complete_prefix(path: &Path, mut end: u64) -> io::Result<u64> {
    let mut file = fs::File::open(path)?;
    let mut buffer = [0u8; 8192];
    while end > 0 {
        let start = end.saturating_sub(buffer.len() as u64);
        let block = &mut buffer[..(end - start) as usize];
        file.seek(SeekFrom::Start(start))?;
        file.read_exact(block)?;
        if let Some(index) = block.iter().rposition(|&b| b == b'\n') {
            return Ok(start + index as u64 + 1);
        }
        end = start;
    }
    Ok(0)
}

/// Move a caller-supplied boundary forward to the start of the next line, in a transcript of
/// `size` bytes.
fn align_to_line_start(path: &Path, cursor: u64, size: u64) -> io::Result<u64> {
    if cursor == 0 {
        return Ok(0);
    }
    if cursor >= size {
        return Ok(size);
    }
    let mut file = LogFile::open_at(path, cursor - 1)?.take(size - cursor + 1);
    let mut previous = [0u8; 1];
    file.read_exact(&mut previous)?;
    if previous[0] == b'\n' {
        return Ok(cursor);
    }
    let mut position = cursor;
    let mut buffer = [0u8; 8192];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            return Ok(size);
        }
        if let Some(index) = buffer[..read].iter().position(|byte| *byte == b'\n') {
            return Ok(position + index as u64 + 1);
        }
        position += read as u64;
    }
}

/// Read the complete lines after `cursor`; return the messages found and the
/// boundary after the last line they account for. `lines` counts the lines
/// before `cursor` and is moved past the lines read; `seen` holds the person's
/// messages already returned or read. Once `limit` messages are found, the
/// lines after them are still read up to the next message, so that a copy of a
/// message already returned is not left for the next call.
fn scan(
    path: &Path,
    size: u64,
    reader: &mut LogReader,
    lines: &mut u64,
    cursor: u64,
    seen: &mut Seen,
    request: &FollowRequest,
) -> io::Result<(Vec<Message>, u64)> {
    if size <= cursor {
        return Ok((Vec::new(), cursor));
    }
    let input = BufReader::new(LogFile::open_at(path, cursor)?);
    let mut bounded = input.take(size - cursor);
    let mut line = Vec::new();
    let mut messages = Vec::new();
    let mut position = cursor;
    let mut end = cursor;
    while let Some(read) = corpus::read_bounded_line(&mut bounded, &mut line)? {
        if !read.complete {
            break;
        }
        let record = reader.read(&line, position, read.oversized);
        let byte_start = position;
        position += read.total_len;
        *lines += 1;
        let found = message(&record, request, seen, *lines, byte_start, read.total_len);
        if let Some(found) = found {
            if messages.len() >= request.limit {
                break;
            }
            messages.push(found);
        }
        end = position;
    }
    Ok((messages, end))
}

fn value<'a>(fields: &'a [Field], path: &str) -> Option<&'a str> {
    fields
        .iter()
        .find(|field| field.path == path)
        .map(|field| field.value.as_str())
}

#[derive(Default)]
struct Seen {
    session: String,
    turn: String,
    humans: SeenMessages,
    last_assistant: Option<(bool, String, String)>,
}

impl Seen {
    /// The two native representations can arrive on different calls to follow.
    fn observe(&mut self, record: &ReadRecord) -> Option<(String, usize)> {
        let meta = &record.event.meta;
        let session = meta.session.as_deref().unwrap_or_default();
        let turn = meta.turn.as_deref().unwrap_or_default();
        if self.session != session || self.turn != turn {
            *self = Self {
                session: session.to_owned(),
                turn: turn.to_owned(),
                ..Self::default()
            };
        }
        let timestamp = meta.timestamp.as_deref().unwrap_or_default();
        if persons_message(meta.sender.as_str(), &meta.via).is_some() {
            self.last_assistant = None;
            let (text, images) = human_text_from_body(&record.event.body);
            return self
                .humans
                .first(
                    timestamp,
                    &text,
                    &meta.via,
                    meta.call_id.as_deref().unwrap_or(""),
                )
                .then_some((text, images));
        }
        let text = message_text(&record.fields)?;
        if meta.sender == Sender::Assistant {
            let is_event = meta.event_type.as_deref() == Some("agent_message");
            if self
                .last_assistant
                .as_ref()
                .is_some_and(|(event, time, previous)| {
                    *event != is_event && timestamp == time && text.trim() == previous
                })
            {
                self.last_assistant = None;
                return None;
            }
            self.last_assistant = Some((is_event, timestamp.to_owned(), text.trim().to_owned()));
        }
        Some((text, 0))
    }
}

/// Read a Codex message with the same text and deduplication as said. Only the
/// unfiltered view includes imported copies and messages from every sender.
fn message(
    record: &ReadRecord,
    request: &FollowRequest,
    seen: &mut Seen,
    line: u64,
    byte_start: u64,
    byte_len: u64,
) -> Option<Message> {
    let meta = &record.event.meta;
    let persons = persons_message(meta.sender.as_str(), &meta.via);
    let (text, images) = seen.observe(record)?;
    if request
        .session
        .as_ref()
        .is_some_and(|session| meta.session.as_ref() != Some(session))
    {
        return None;
    }
    let wanted = match request.sender.as_str() {
        "any" => true,
        "human" => persons == Some(PersonsMessage::Own),
        sender => meta.sender.as_str() == sender,
    };
    if !wanted {
        return None;
    }
    let timestamp = meta.timestamp.clone().unwrap_or_default();
    if text.trim().is_empty() && images == 0 {
        return None;
    }
    if let Some(prefix) = &request.prefix {
        if !text.trim_start().starts_with(prefix.as_str()) {
            return None;
        }
    }
    Some(Message {
        sender: meta.sender.as_str(),
        via: meta.via.clone(),
        timestamp,
        line,
        byte_start,
        byte_len,
        text,
        images,
    })
}

/// The text of a record that carries a message of another sender than the person.
fn message_text(fields: &[Field]) -> Option<String> {
    match (value(fields, "/type")?, value(fields, "/payload/type")?) {
        ("event_msg", "agent_message") => {
            return value(fields, "/payload/message").map(str::to_owned)
        }
        ("response_item", "message") => {}
        _ => return None,
    }
    let content_prefix = "/payload/content/";
    let mut parts = Vec::new();
    for field in fields {
        let Some(rest) = field.path.strip_prefix(content_prefix) else {
            continue;
        };
        let Some(index) = rest.strip_suffix("/text") else {
            continue;
        };
        if index.contains('/') {
            continue;
        }
        let type_path = format!("{}{}/type", content_prefix, index);
        let part_type = value(fields, &type_path).unwrap_or("");
        if !matches!(part_type, "input_text" | "output_text") {
            continue;
        }
        parts.push(field.value.as_str());
    }
    Some(parts.join("\n"))
}

fn print_result(
    disposition: &str,
    target: &Target,
    after_byte: u64,
    messages: &[Message],
) -> io::Result<()> {
    let source_path = target.path.to_string_lossy();
    let messages = messages.iter().map(|message| {
        json::Object::new()
            .name("sender", message.sender)
            .name("via", &message.via)
            .name("timestamp", &message.timestamp)
            .text("text", &message.text)
            .number("images", message.images as u64)
            .raw(
                "source_ref",
                &json::source_ref(
                    &target.source_id,
                    &source_path,
                    Some(message.line),
                    message.byte_start,
                    message.byte_len,
                ),
            )
            .finish()
    });
    output::write_line(
        &json::Object::new()
            .name("disposition", disposition)
            .name("source_id", &target.source_id)
            .name("source_path", &source_path)
            .number("after_byte", after_byte)
            .raw("messages", &json::array(messages))
            .finish(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    const CODEX_THREAD: &str = concat!(
        r#"{"timestamp":"2026-09-01T00:00:00Z","type":"session_meta","payload":{"id":"t1"}}"#,
        "\n",
        r#"{"timestamp":"2026-09-01T00:00:01Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"the person's words"}]}}"#,
        "\n",
    );

    fn request(sender: &str) -> FollowRequest {
        FollowRequest {
            source_id: None,
            session: None,
            path: None,
            after_byte: Some(0),
            seconds: 0,
            sender: sender.to_string(),
            prefix: None,
            limit: 20,
        }
    }

    /// A transcript whose format is inferred from its records.
    fn transcript(name: &str, contents: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "ebira-follow-{}-{}.jsonl",
            name,
            std::process::id()
        ));
        fs::write(&path, contents).expect("write transcript");
        path
    }

    /// The messages after `cursor` from `sender`, read as `run` reads them without a corpus.
    fn follow(path: &Path, cursor: u64, sender: &str) -> Option<(Vec<Message>, u64)> {
        let (mut reader, mut lines) =
            corpus::log_reader_at(&BTreeMap::new(), path, cursor).expect("reader")?;
        let mut seen = Seen::default();
        Some(
            scan(
                path,
                transcript_len(path).expect("transcript length"),
                &mut reader,
                &mut lines,
                cursor,
                &mut seen,
                &request(sender),
            )
            .expect("scan"),
        )
    }

    fn append(path: &Path, contents: &str) {
        fs::OpenOptions::new()
            .append(true)
            .open(path)
            .and_then(|mut file| file.write_all(contents.as_bytes()))
            .expect("append records");
    }

    #[test]
    fn a_transcript_written_before_following_is_read_by_sender() {
        let path = transcript("before", CODEX_THREAD);
        let (messages, cursor) = follow(&path, 0, "human").expect("a complete record");
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].text, "the person's words");
        assert_eq!(cursor, CODEX_THREAD.len() as u64);
        let line = CODEX_THREAD.lines().nth(1).expect("message line");
        assert_eq!(
            (messages[0].line, messages[0].byte_len),
            (2, line.len() as u64 + 1),
            "the line number and the range, newline included, are those of corpus references"
        );
        fs::remove_file(path).expect("remove transcript");
    }

    #[test]
    fn a_transcript_first_written_while_following_is_read_by_sender() {
        let path = transcript("after", "");
        assert!(
            follow(&path, 0, "human").is_none(),
            "nothing is read before the transcript says which agent writes it"
        );
        append(&path, CODEX_THREAD);
        let (messages, _) = follow(&path, 0, "human").expect("a complete record");
        assert_eq!(
            messages.len(),
            1,
            "the first message is the person's once the format is known"
        );
        assert_eq!(messages[0].sender, "human");
        fs::remove_file(path).expect("remove transcript");
    }

    #[test]
    fn a_codex_child_thread_written_while_following_is_known_from_its_first_record() {
        let directory = std::env::temp_dir()
            .join(format!("ebira-follow-child-{}", std::process::id()))
            .join(".codex")
            .join("sessions");
        fs::create_dir_all(&directory).expect("create session directory");
        let path = directory.join("rollout-child.jsonl");
        fs::write(&path, "").expect("write empty rollout");
        assert!(
            follow(&path, 0, "human").is_none(),
            "an empty rollout does not say who started it"
        );
        append(
            &path,
            concat!(
                r#"{"timestamp":"2026-09-01T00:00:00Z","type":"session_meta","payload":{"id":"child","parent_thread_id":"parent"}}"#,
                "\n",
                r#"{"timestamp":"2026-09-01T00:00:01Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"audit the parser"}]}}"#,
                "\n",
            ),
        );
        let (messages, _) = follow(&path, 0, "human").expect("a complete record");
        assert!(
            messages.is_empty(),
            "the parent thread's prompt is another agent's, not the person's"
        );
        let (messages, _) = follow(&path, 0, "agent").expect("a complete record");
        assert_eq!(messages.len(), 1);
        fs::remove_dir_all(
            directory
                .parent()
                .and_then(Path::parent)
                .expect("test root"),
        )
        .expect("remove test root");
    }

    #[test]
    fn an_imported_conversation_is_not_the_persons_next_message() {
        let imported = concat!(
            r#"{"timestamp":"2026-09-01T00:00:00Z","type":"session_meta","payload":{"id":"t2"}}"#,
            "\n",
            r#"{"timestamp":"2026-09-01T00:00:00Z","type":"event_msg","payload":{"type":"task_started","turn_id":"external-import-turn-1"}}"#,
            "\n",
        );
        let copy = concat!(
            r#"{"timestamp":"2026-09-01T00:00:00Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"words from the other agent's session"}]}}"#,
            "\n",
        );
        let own = concat!(
            r#"{"timestamp":"2026-09-01T00:05:00Z","type":"event_msg","payload":{"type":"task_started","turn_id":"turn-2"}}"#,
            "\n",
            r#"{"timestamp":"2026-09-01T00:05:01Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"new words"}]}}"#,
            "\n",
        );
        let path = transcript("imported", &format!("{imported}{copy}{own}"));
        let (messages, _) = follow(&path, 0, "human").expect("a complete record");
        let texts = messages.iter().map(|m| m.text.as_str()).collect::<Vec<_>>();
        assert_eq!(texts, ["new words"]);
        // Started after the record that opened the import turn, the reader still knows it.
        let (messages, _) = follow(&path, imported.len() as u64, "any").expect("a complete record");
        let copy_message = messages
            .iter()
            .find(|m| m.text == "words from the other agent's session")
            .expect("the copy is a message");
        assert_eq!(
            (copy_message.sender, copy_message.via.as_str()),
            ("human", "imported")
        );
        fs::remove_file(path).expect("remove transcript");
    }
}
