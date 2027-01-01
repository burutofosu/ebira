use crate::core::TimelineRef;
use crate::corpus::{self, SourceEntry, TimelineRun};
use crate::format::{self, parse_event_header, EventHeader};
use crate::logfile::LogFile;
use crate::time::{self, Range};
use crate::{json, output};
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::Instant;

const SEARCH_BUFFER_SIZE: usize = 1024 * 1024;
const TIMELINE_SNIPPET_BYTES: usize = 240;
/// Values listed per facet.
const FACET_LIMIT: usize = 50;
const SNIPPET_CONTEXT_BYTES: usize = 120;
const BODY_CHUNK_SIZE: usize = 64 * 1024;
const HISTORY_SAMPLES_PER_DATE: usize = 4;
const HISTORY_NEXT_ACTION_LIMIT: usize = 12;
const HISTORY_MAP_FACET_LIMIT: usize = 12;
const HISTORY_MAP_DATE_LIMIT: usize = 12;
const MAX_TIMELINE_PAGE_EVENTS: usize = 100_000;
const MAX_CONTEXT_BYTES: u64 = 4 * 1024 * 1024;

#[cfg(test)]
#[path = "search_actions_tests.rs"]
mod action_tests;

#[derive(Clone, Debug, Default)]
pub struct SearchRequest {
    pub query: String,
    pub limit: usize,
    pub offset: u64,
    pub operation: String,
    pub source_id: Option<String>,
    pub session: Option<String>,
    /// Case-insensitive substring of the working directory the record was written in.
    pub cwd: Option<String>,
    pub role: Option<String>,
    pub kind: Option<String>,
    pub sender: Option<String>,
    pub from: Option<String>,
    pub to: Option<String>,
    /// `from` and `to` read as one range (`time::Range`).
    pub range: Range,
    pub date_limit: usize,
    pub date_offset: u64,
    pub offset_minutes: i64,
    pub fold_ascii_case: bool,
    pub raw: bool,
    /// `--order desc`: the newest matches first. The default stays chronological.
    pub newest_first: bool,
    /// `--format text`: the matches as text to read, instead of one JSON object.
    pub text_format: bool,
}

#[derive(Clone, Debug, Default)]
pub struct TimelineRequest {
    pub offset_minutes: i64,
    pub date: Option<String>,
    pub from: Option<String>,
    pub to: Option<String>,
    pub range: Range,
    pub source_id: Option<String>,
    pub session: Option<String>,
    pub role: Option<String>,
    pub kind: Option<String>,
    pub sender: Option<String>,
    pub limit: usize,
    pub offset: u64,
    pub order: TimelineOrder,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum TimelineOrder {
    Asc,
    #[default]
    Desc,
}

impl TimelineOrder {
    fn as_str(self) -> &'static str {
        match self {
            Self::Asc => "asc",
            Self::Desc => "desc",
        }
    }
}

#[derive(Default)]
struct SearchStats {
    scanned_bytes: u64,
    scanned_files: u64,
    matched_events: u64,
    returned: Vec<SearchHit>,
    facets: Facets,
    timeline: BTreeMap<String, TimelineBucket>,
    scanned_records: u64,
    unreadable_records: u64,
    unreachable_sources: BTreeSet<String>,
}

/// A worker reads the segments of each source together. Keep only its current log,
/// including a failed open, so descriptors and decompression buffers stay bounded.
#[derive(Default)]
struct SourceReaders {
    current: Option<(String, Option<LogFile>)>,
}

impl SourceReaders {
    fn get(
        &mut self,
        source_id: &str,
        catalog: &BTreeMap<String, SourceEntry>,
    ) -> Option<&mut LogFile> {
        if self.current.as_ref().is_none_or(|(id, _)| id != source_id) {
            self.current = None;
            let log = catalog
                .get(source_id)
                .and_then(|entry| corpus::open_log(entry).0);
            self.current = Some((source_id.to_owned(), log));
        }
        self.current.as_mut()?.1.as_mut()
    }
}

#[derive(Default)]
struct Facets {
    source: BTreeMap<String, u64>,
    session: BTreeMap<String, u64>,
    kind: BTreeMap<String, u64>,
    sender: BTreeMap<String, u64>,
    date: BTreeMap<String, u64>,
}

#[derive(Clone, Debug)]
struct SearchHit {
    header: EventHeader,
    source_path: String,
    /// The path of the field whose value holds the query; none for raw records and listings.
    field: Option<String>,
    /// The text quoted from the record; none when it has none, or was not read.
    snippet: Option<String>,
    /// The instant of `header.timestamp` at the corpus offset, for ordering.
    instant: Option<i128>,
}

#[derive(Default)]
struct TimelineBucket {
    matched_events: u64,
    source: BTreeMap<String, u64>,
    session: BTreeMap<String, u64>,
    kind: BTreeMap<String, u64>,
    samples: Vec<SearchHit>,
    sample_kinds: BTreeSet<String>,
}

struct ScanWorkspace {
    chunk: Vec<u8>,
    combined: Vec<u8>,
    overlap: Vec<u8>,
    folded: Vec<u8>,
    /// One corpus body, read whole to search its values.
    body: Vec<u8>,
    fold_ascii_case: bool,
}

impl ScanWorkspace {
    fn new(query_len: usize, fold_ascii_case: bool) -> Self {
        let chunk_size = BODY_CHUNK_SIZE.max(query_len);
        Self {
            chunk: vec![0; chunk_size],
            combined: Vec::with_capacity(chunk_size.saturating_add(query_len)),
            overlap: Vec::with_capacity(query_len.saturating_sub(1)),
            folded: Vec::with_capacity(chunk_size.saturating_add(query_len)),
            body: Vec::new(),
            fold_ascii_case,
        }
    }

    fn haystack(&mut self) -> &[u8] {
        if !self.fold_ascii_case {
            return &self.combined;
        }
        self.folded.clear();
        self.folded
            .extend(self.combined.iter().map(u8::to_ascii_lowercase));
        &self.folded
    }
}

pub fn run(root: &Path, request: SearchRequest) -> io::Result<()> {
    if request.limit == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "--limit must be at least 1",
        ));
    }
    if request.query.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "query is empty",
        ));
    }
    let started = Instant::now();
    let catalog = corpus::source_catalog(root)?;
    let scope = corpus::scope(
        &catalog,
        request.source_id.as_deref(),
        request.session.as_deref(),
    );
    let files = scope.files(root)?;
    let stats = scan_parallel(&files, &catalog, &request)?;

    let duration_ms = started.elapsed().as_millis() as u64;
    let output = if is_history_request(&request) {
        history_json(root, &request, &scope, &files, &stats, duration_ms)?
    } else if request.text_format {
        let coverage = coverage_stats(root, &scope, &files, &request, &stats)?;
        let mut text = text_header(&request, &coverage, None);
        text.push_str(&text_matches(&request, &stats, &coverage));
        text
    } else {
        search_json(root, &request, &scope, &files, &stats, duration_ms)?
    };
    output::write(&output)
}

/// Several literal texts, found in one pass over the corpus. Each query gets the matches,
/// facets, and pages a search for it alone would give; the scan, its coverage, and the filters
/// are shared. `request.query` is not read.
pub fn run_many(root: &Path, request: SearchRequest, queries: &[String]) -> io::Result<()> {
    let started = Instant::now();
    let catalog = corpus::source_catalog(root)?;
    let found = find_many(root, &catalog, &request, queries)?;
    let duration_ms = started.elapsed().as_millis() as u64;
    if request.text_format && !is_history_request(&request) {
        let first = found
            .stats
            .first()
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "no query was given"))?;
        let coverage = coverage_stats(root, &found.scope, &found.files, &request, first)?;
        let mut text = text_header(&request, &coverage, Some(queries.len()));
        for (query, stats) in queries.iter().zip(&found.stats) {
            text.push_str(&format!(
                "\n## {}: {} of {} records\n",
                json::string(query),
                stats.returned.len(),
                stats.matched_events
            ));
            text.push_str(&text_matches(&request, stats, &coverage));
        }
        return output::write(&text);
    }
    output::write(&many_json(root, &request, queries, &found, duration_ms)?)
}

/// The first line of `search --format text`: what was searched, in which order and zone, and
/// what the corpus does not hold yet.
fn text_header(request: &SearchRequest, coverage: &Coverage, queries: Option<usize>) -> String {
    let what = match queries {
        Some(count) => format!("{count} queries"),
        None => format!("records holding {}", json::string(&request.query)),
    };
    format!(
        "# ebira search: {what}{}, {}, times in {} (stale sources: {}, unreachable sources: {}, incomplete sources: {})\n",
        if request.raw {
            " in the original records"
        } else {
            ""
        },
        if request.newest_first {
            "newest first"
        } else {
            "oldest first"
        },
        time::zone(request.offset_minutes),
        coverage.stale_sources,
        coverage.unreachable_sources,
        coverage.incomplete_sources,
    )
}

/// One query's page of matches as text: each record's local time, sender, and the reference
/// `ebira context` takes, then the field and the quoted text.
fn text_matches(request: &SearchRequest, stats: &SearchStats, coverage: &Coverage) -> String {
    let mut text = String::new();
    if request.raw && coverage.unreadable_records > 0 {
        text.push_str(&format!(
            "\n# {} records changed or could not be read. Check the logs and run `ebira sync` before retrying.\n",
            coverage.unreadable_records,
        ));
    }
    if stats.matched_events == 0 {
        // What the JSON view's disposition says, so that no match is not taken for absence.
        text.push_str(&format!("\n# no match: {}", coverage.empty_disposition()));
        text.push_str(if request.raw {
            "\n"
        } else {
            "; the corpus keeps selected fields and shortened tool output, so search the \
             original records with --raw before calling it absent\n"
        });
    }
    for hit in &stats.returned {
        let header = &hit.header;
        text.push_str(&format!(
            "\n[{}] {} ({}, via: {}) session={} source-id={} byte={}+{}\n",
            time::shown_minute(&header.timestamp, request.offset_minutes),
            header.sender,
            header.kind,
            if header.via.is_empty() {
                "unspecified"
            } else {
                &header.via
            },
            header.session,
            header.source_id,
            header.byte_start,
            header.byte_len,
        ));
        match (&hit.field, &hit.snippet) {
            (Some(field), Some(snippet)) => text.push_str(&format!("{field}: {snippet}\n")),
            (None, Some(snippet)) => text.push_str(&format!("{snippet}\n")),
            _ => {}
        }
    }
    let page_end = request.offset.saturating_add(stats.returned.len() as u64);
    if stats.matched_events > page_end {
        text.push_str(&format!("\n# more: --offset {page_end}\n"));
    }
    text
}

/// What one pass over the corpus found for several queries.
struct ManyFound<'a> {
    scope: corpus::Scope<'a>,
    files: Vec<std::path::PathBuf>,
    /// One per query, in their order.
    stats: Vec<SearchStats>,
}

/// Scans the corpus once for every query, also collecting date maps for history requests.
fn find_many<'a>(
    root: &Path,
    catalog: &'a BTreeMap<String, SourceEntry>,
    request: &SearchRequest,
    queries: &[String],
) -> io::Result<ManyFound<'a>> {
    if request.limit == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "--limit must be at least 1",
        ));
    }
    if queries.is_empty() || queries.iter().any(String::is_empty) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "query is empty",
        ));
    }
    if request.raw {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "several --query work with search and history, without --raw",
        ));
    }
    let scope = corpus::scope(
        catalog,
        request.source_id.as_deref(),
        request.session.as_deref(),
    );
    let files = scope.files(root)?;
    let folded = queries
        .iter()
        .map(|query| fold_query(query, request.fold_ascii_case))
        .collect::<Vec<_>>();
    let stats = scan_many(&files, catalog, request, &folded)?;
    Ok(ManyFound {
        scope,
        files,
        stats,
    })
}

pub fn timeline(root: &Path, request: TimelineRequest) -> io::Result<()> {
    if request.limit == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "--limit must be at least 1",
        ));
    }
    let started = Instant::now();
    let catalog = corpus::source_catalog(root)?;
    if !corpus::timeline_catalog_present(root) {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "the corpus has no timeline.tsv; rebuild it with `ebira timeline --rebuild`",
        ));
    }
    let runs_by_source = corpus::timeline_catalog(root)?;
    if request.date.is_some() {
        return timeline_events(root, &catalog, &runs_by_source, &request, started);
    }
    if request.session.is_some()
        || request.role.is_some()
        || request.kind.is_some()
        || request.sender.is_some()
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "--session, --role, --kind, and --sender need --date: the date map counts runs of records",
        ));
    }
    let scope = corpus::scope(&catalog, request.source_id.as_deref(), None);
    let mut dates = BTreeMap::<String, TimelineMapBucket>::new();
    for (source_id, runs) in &runs_by_source {
        if !scope.contains(source_id) {
            continue;
        }
        for run in runs {
            if !request.range.is_unbounded()
                && (run.date == "undated"
                    || !request
                        .range
                        .touches_date(&run.date, request.offset_minutes))
            {
                continue;
            }
            let source_path = catalog
                .get(source_id)
                .map(|entry| entry.path.as_str())
                .unwrap_or_default();
            if request
                .range
                .has_time_bound_on(&run.date, request.offset_minutes)
            {
                // Only full days can reuse the precomputed totals and references.
                let path = corpus::timeline_corpus_file(root, &run.corpus_file)?;
                let mut sessions = BTreeSet::new();
                let mut first = true;
                scan_timeline_run(&path, run, source_path, &request, |hit| {
                    let bucket = dates.entry(run.date.clone()).or_default();
                    if first {
                        first = false;
                        bucket.source_ids.insert(source_id.clone());
                        bucket.runs += 1;
                    }
                    bucket.event_count += 1;
                    if !hit.header.session.is_empty() && sessions.insert(hit.header.session.clone())
                    {
                        bucket.session_count += 1;
                    }
                    *bucket
                        .kind_counts
                        .entry(hit.header.kind.clone())
                        .or_default() += 1;
                    choose_timeline_pointer(&mut bucket.first, hit.clone(), false);
                    choose_timeline_pointer(&mut bucket.last, hit, true);
                })?;
                continue;
            }
            let bucket = dates.entry(run.date.clone()).or_default();
            bucket.event_count = bucket.event_count.saturating_add(run.bucket.event_count);
            bucket.session_count = bucket
                .session_count
                .saturating_add(run.bucket.session_count);
            bucket.source_ids.insert(source_id.clone());
            bucket.runs = bucket.runs.saturating_add(1);
            for (kind, count) in &run.bucket.kind_counts {
                *bucket.kind_counts.entry(kind.clone()).or_default() = bucket
                    .kind_counts
                    .get(kind)
                    .copied()
                    .unwrap_or(0)
                    .saturating_add(*count);
            }
            if let Some(reference) = run.bucket.first.as_ref() {
                choose_timeline_pointer(
                    &mut bucket.first,
                    timeline_hit(source_id, source_path, reference, request.offset_minutes),
                    false,
                );
            }
            if let Some(reference) = run.bucket.last.as_ref() {
                choose_timeline_pointer(
                    &mut bucket.last,
                    timeline_hit(source_id, source_path, reference, request.offset_minutes),
                    true,
                );
            }
        }
    }
    print_timeline_map(
        root,
        &scope,
        &runs_by_source,
        &dates,
        &request,
        started.elapsed().as_millis() as u64,
    )
}

#[derive(Default)]
struct TimelineMapBucket {
    event_count: u64,
    session_count: u64,
    source_ids: BTreeSet<String>,
    kind_counts: BTreeMap<String, u64>,
    runs: u64,
    first: Option<SearchHit>,
    last: Option<SearchHit>,
}

fn timeline_date_order(left: &str, right: &str, order: TimelineOrder) -> Ordering {
    match (left == "undated", right == "undated") {
        (true, true) => Ordering::Equal,
        (true, false) => Ordering::Greater,
        (false, true) => Ordering::Less,
        (false, false) => {
            let ordering = left.cmp(right);
            if order == TimelineOrder::Desc {
                ordering.reverse()
            } else {
                ordering
            }
        }
    }
}

fn choose_timeline_pointer(target: &mut Option<SearchHit>, candidate: SearchHit, latest: bool) {
    let replace = target
        .as_ref()
        .map(|current| {
            let ordering = timeline_hit_order(current, &candidate);
            if latest {
                ordering == Ordering::Less
            } else {
                ordering == Ordering::Greater
            }
        })
        .unwrap_or(true);
    if replace {
        *target = Some(candidate);
    }
}

/// Hits in time order: by the instant they name, then by source and position. Records whose
/// timestamp cannot be read come last.
fn timeline_hit_order(left: &SearchHit, right: &SearchHit) -> Ordering {
    instant_order(left, right)
        .then_with(|| left.header.source_id.cmp(&right.header.source_id))
        .then_with(|| left.header.event_index.cmp(&right.header.event_index))
}

fn instant_order(left: &SearchHit, right: &SearchHit) -> Ordering {
    match (left.instant, right.instant) {
        (Some(left_at), Some(right_at)) => left_at
            .cmp(&right_at)
            .then_with(|| left.header.timestamp.cmp(&right.header.timestamp)),
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => (left.header.timestamp.is_empty(), &left.header.timestamp)
            .cmp(&(right.header.timestamp.is_empty(), &right.header.timestamp)),
    }
}

/// Search pages: chronological by default, newest first with `--order desc`. Records without
/// a timestamp sort last either way.
fn search_hit_order(left: &SearchHit, right: &SearchHit, newest_first: bool) -> Ordering {
    if !newest_first {
        return timeline_hit_order(left, right);
    }
    let readable_first = left.instant.is_none().cmp(&right.instant.is_none());
    readable_first.then_with(|| timeline_hit_order(right, left))
}

fn timeline_order(left: &SearchHit, right: &SearchHit, order: TimelineOrder) -> Ordering {
    let ordering = timeline_hit_order(left, right);
    if order == TimelineOrder::Desc {
        ordering.reverse()
    } else {
        ordering
    }
}

struct TimelinePage {
    hits: Vec<SearchHit>,
    total: u64,
    order: TimelineOrder,
    capacity: usize,
}

impl TimelinePage {
    fn new(request: &TimelineRequest) -> io::Result<Self> {
        let offset = usize::try_from(request.offset).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "timeline offset is too large for this process",
            )
        })?;
        let capacity = offset.checked_add(request.limit).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "timeline page range is too large",
            )
        })?;
        if capacity > MAX_TIMELINE_PAGE_EVENTS {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "timeline page range exceeds {} events",
                    MAX_TIMELINE_PAGE_EVENTS
                ),
            ));
        }
        Ok(Self {
            hits: Vec::with_capacity(capacity),
            total: 0,
            order: request.order,
            capacity,
        })
    }

    fn push(&mut self, hit: SearchHit) {
        self.total = self.total.saturating_add(1);
        let position = self
            .hits
            .binary_search_by(|current| timeline_order(current, &hit, self.order))
            .unwrap_or_else(|position| position);
        if position >= self.capacity && self.hits.len() >= self.capacity {
            return;
        }
        self.hits.insert(position, hit);
        if self.hits.len() > self.capacity {
            self.hits.pop();
        }
    }
}

fn timeline_hit(
    source_id: &str,
    source_path: &str,
    reference: &TimelineRef,
    offset_minutes: i64,
) -> SearchHit {
    SearchHit {
        instant: time::instant(&reference.timestamp, offset_minutes),
        header: EventHeader {
            event_index: reference.event_index,
            source_id: source_id.to_string(),
            line: reference.line,
            byte_start: reference.byte_start,
            byte_len: reference.byte_len,
            session: reference.session.clone(),
            turn: reference.turn.clone(),
            role: reference.role.clone(),
            kind: reference.kind.clone(),
            timestamp: reference.timestamp.clone(),
            ..EventHeader::default()
        },
        source_path: source_path.to_string(),
        field: None,
        snippet: None,
    }
}

fn print_timeline_map(
    root: &Path,
    scope: &corpus::Scope,
    runs_by_source: &BTreeMap<String, Vec<TimelineRun>>,
    dates: &BTreeMap<String, TimelineMapBucket>,
    request: &TimelineRequest,
    duration_ms: u64,
) -> io::Result<()> {
    let expected_sources = scope
        .sources
        .iter()
        .filter(|entry| entry.event_count > 0)
        .count();
    let covered_sources = scope
        .sources
        .iter()
        .filter(|entry| entry.event_count > 0 && runs_by_source.contains_key(&entry.source_id))
        .count();
    let incomplete_sources = scope
        .sources
        .iter()
        .filter(|entry| !corpus::source_is_complete(entry))
        .count();
    let staleness = corpus::Staleness::of(scope.sources.iter().copied());
    let missing_sources = expected_sources.saturating_sub(covered_sources);
    let disposition = if dates.is_empty() && !scope.sources.is_empty() {
        "timeline_map_empty"
    } else if missing_sources > 0 || incomplete_sources > 0 {
        "timeline_map_partial"
    } else {
        "timeline_map_ready"
    };
    let page_start = usize::try_from(request.offset)
        .unwrap_or(usize::MAX)
        .min(dates.len());
    let limit = request.limit;
    let mut date_entries = dates.iter().collect::<Vec<_>>();
    date_entries.sort_by(|(left, _), (right, _)| timeline_date_order(left, right, request.order));
    let selected = date_entries
        .into_iter()
        .skip(page_start)
        .take(limit)
        .collect::<Vec<_>>();
    let page_end = request.offset.saturating_add(selected.len() as u64);
    let has_more = page_end < dates.len() as u64;
    let listed = selected.into_iter().map(|(date, bucket)| {
        json::Object::new()
            .name("date", date)
            .number("event_count", bucket.event_count)
            .number("session_run_occurrences", bucket.session_count)
            .number("source_count", bucket.source_ids.len() as u64)
            .number("runs", bucket.runs)
            .raw("kind_counts", &facet_json(&bucket.kind_counts, FACET_LIMIT))
            .raw(
                "first",
                &json::or_null(
                    bucket
                        .first
                        .as_ref()
                        .map(|hit| timeline_map_hit_json(hit, request.offset_minutes)),
                ),
            )
            .raw(
                "last",
                &json::or_null(
                    bucket
                        .last
                        .as_ref()
                        .map(|hit| timeline_map_hit_json(hit, request.offset_minutes)),
                ),
            )
            .finish()
    });
    let mut action_dates = dates.keys().collect::<Vec<_>>();
    action_dates.sort_by(|left, right| timeline_date_order(left, right, request.order));
    let actions = action_dates
        .into_iter()
        .skip(page_start)
        .take(limit.min(12))
        .map(|date| timeline_next_action(root, request, date));
    output::write_line(
        &json::Object::new()
            .name("disposition", disposition)
            .name("mode", "timeline_map")
            .name("order", request.order.as_str())
            .name(
                "coverage",
                if missing_sources == 0 && incomplete_sources == 0 {
                    "complete"
                } else {
                    "partial"
                },
            )
            .number("source_count", expected_sources as u64)
            .number("covered_sources", covered_sources as u64)
            .number("missing_sources", missing_sources as u64)
            .number("incomplete_sources", incomplete_sources as u64)
            .number("stale_sources", staleness.stale_sources)
            .number("unscanned_source_bytes", staleness.unscanned_source_bytes)
            .number("date_count", dates.len() as u64)
            .number("returned_dates", listed.len() as u64)
            .number("offset", request.offset)
            .number("duration_ms", duration_ms)
            .boolean("truncated", has_more)
            .optional_number("next_offset", has_more.then_some(page_end))
            .raw("dates", &json::array(listed))
            .raw("next_actions", &json::array(actions))
            .finish(),
    )
}

fn timeline_events(
    root: &Path,
    catalog: &BTreeMap<String, SourceEntry>,
    runs_by_source: &BTreeMap<String, Vec<TimelineRun>>,
    request: &TimelineRequest,
    started: Instant,
) -> io::Result<()> {
    let date = request.date.as_deref().unwrap_or("undated");
    let scope = corpus::scope(
        catalog,
        request.source_id.as_deref(),
        request.session.as_deref(),
    );
    let mut runs = Vec::new();
    for (source_id, source_runs) in runs_by_source {
        if !scope.contains(source_id) {
            continue;
        }
        for run in source_runs {
            if run.date == date {
                runs.push(run);
            }
        }
    }
    let mut page = TimelinePage::new(request)?;
    let mut scanned_bytes = 0u64;
    let mut scanned_runs = 0u64;
    for run in &runs {
        let path = corpus::timeline_corpus_file(root, &run.corpus_file)?;
        let source_path = catalog
            .get(&run.source_id)
            .map(|entry| entry.path.clone())
            .unwrap_or_default();
        scanned_bytes =
            scanned_bytes.saturating_add(run.corpus_end.saturating_sub(run.corpus_start));
        scanned_runs = scanned_runs.saturating_add(1);
        scan_timeline_run(&path, run, &source_path, request, |hit| page.push(hit))?;
    }
    let total = page.total;
    let start = usize::try_from(request.offset)
        .unwrap_or(usize::MAX)
        .min(page.hits.len());
    let page_hits = page
        .hits
        .into_iter()
        .skip(start)
        .take(request.limit.max(1))
        .collect::<Vec<_>>();
    let page_end = request.offset.saturating_add(page_hits.len() as u64);
    let has_more = page_end < total;
    let incomplete = runs.iter().any(|run| {
        catalog
            .get(&run.source_id)
            .map(|entry| !corpus::source_is_complete(entry))
            .unwrap_or(true)
    });
    let disposition = if incomplete {
        "timeline_events_partial"
    } else if total == 0 {
        "no_events_for_date"
    } else {
        "timeline_events_ready"
    };
    let staleness = corpus::Staleness::of(scope.sources.iter().copied());
    output::write_line(
        &json::Object::new()
            .name("disposition", disposition)
            .name("mode", "timeline_events")
            .name("date", date)
            .name("order", request.order.as_str())
            .number("scanned_runs", scanned_runs)
            .number("scanned_bytes", scanned_bytes)
            .number("stale_sources", staleness.stale_sources)
            .number("unscanned_source_bytes", staleness.unscanned_source_bytes)
            .number("total_events", total)
            .number("returned", page_hits.len() as u64)
            .number("offset", request.offset)
            .number("duration_ms", started.elapsed().as_millis() as u64)
            .boolean("truncated", has_more)
            .optional_number("next_offset", has_more.then_some(page_end))
            .raw("events", &hits_json(&page_hits, request.offset_minutes))
            .finish(),
    )
}

fn scan_timeline_run(
    path: &Path,
    run: &TimelineRun,
    source_path: &str,
    request: &TimelineRequest,
    mut accept: impl FnMut(SearchHit),
) -> io::Result<()> {
    let file = File::open(path)?;
    let mut reader = BufReader::with_capacity(SEARCH_BUFFER_SIZE, file);
    reader.seek(SeekFrom::Start(run.corpus_start))?;
    let mut current_offset = run.corpus_start;
    let mut header_line = Vec::new();
    while current_offset < run.corpus_end {
        header_line.clear();
        let read = reader.read_until(b'\n', &mut header_line)?;
        if read == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                format!("{}: timeline run ended before header", path.display()),
            ));
        }
        current_offset = current_offset.saturating_add(read as u64);
        let header = parse_event_header_checked(path, &header_line)?;
        let body_len = header.body_len;
        let head = if request.date.is_some() {
            let mut body = Vec::new();
            read_whole(&mut reader, body_len, &mut body)?;
            values_head(&body, TIMELINE_SNIPPET_BYTES)
        } else {
            skip_body(&mut reader, body_len)?;
            None
        };
        current_offset = current_offset.saturating_add(body_len);
        let mut separator = [0u8; 1];
        reader.read_exact(&mut separator)?;
        if separator[0] != b'\n' {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("{}: missing event separator", path.display()),
            ));
        }
        current_offset = current_offset.saturating_add(1);
        if time::date_bucket(&header.timestamp, request.offset_minutes) != run.date
            || request
                .session
                .as_deref()
                .map(|session| header.session != session)
                .unwrap_or(false)
            || request
                .role
                .as_deref()
                .map(|role| header.role != role)
                .unwrap_or(false)
            || request
                .kind
                .as_deref()
                .map(|kind| header.kind != kind)
                .unwrap_or(false)
            || request
                .sender
                .as_deref()
                .map(|sender| header.sender != sender)
                .unwrap_or(false)
            || !request
                .range
                .contains(&header.timestamp, request.offset_minutes)
        {
            continue;
        }
        accept(SearchHit {
            instant: time::instant(&header.timestamp, request.offset_minutes),
            header,
            source_path: source_path.to_string(),
            field: None,
            snippet: head,
        });
    }
    if current_offset != run.corpus_end {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{}: timeline run offset mismatch", path.display()),
        ));
    }
    Ok(())
}

/// A query as the scan compares it: folded when the search folds ASCII case.
fn fold_query(query: &str, fold_ascii_case: bool) -> String {
    if fold_ascii_case {
        query.to_ascii_lowercase()
    } else {
        query.to_string()
    }
}

#[cfg(test)]
fn scan_sequential(
    files: &[std::path::PathBuf],
    catalog: &BTreeMap<String, SourceEntry>,
    request: &SearchRequest,
) -> io::Result<SearchStats> {
    let query = fold_query(&request.query, request.fold_ascii_case);
    let stats = scan_many_sequential(files, catalog, request, &[query])?;
    Ok(stats.into_iter().next().unwrap_or_default())
}

fn scan_parallel(
    files: &[std::path::PathBuf],
    catalog: &BTreeMap<String, SourceEntry>,
    request: &SearchRequest,
) -> io::Result<SearchStats> {
    let query = fold_query(&request.query, request.fold_ascii_case);
    let stats = scan_many(files, catalog, request, &[query])?;
    Ok(stats.into_iter().next().unwrap_or_default())
}

/// Every query's statistics from one scan of `files`, in the order of `queries` (folded already).
fn scan_many_sequential(
    files: &[std::path::PathBuf],
    catalog: &BTreeMap<String, SourceEntry>,
    request: &SearchRequest,
    queries: &[String],
) -> io::Result<Vec<SearchStats>> {
    let mut stats = queries
        .iter()
        .map(|_| SearchStats::default())
        .collect::<Vec<_>>();
    let mut sources = SourceReaders::default();
    for path in files {
        scan_file(path, catalog, request, queries, &mut stats, &mut sources)?;
    }
    for query_stats in &mut stats {
        query_stats.returned = search_page(std::mem::take(&mut query_stats.returned), request);
    }
    Ok(stats)
}

fn scan_many(
    files: &[std::path::PathBuf],
    catalog: &BTreeMap<String, SourceEntry>,
    request: &SearchRequest,
    queries: &[String],
) -> io::Result<Vec<SearchStats>> {
    if files.len() < 2 || request.offset > 4096 {
        return scan_many_sequential(files, catalog, request, queries);
    }

    let worker_limit = request
        .limit
        .saturating_add(usize::try_from(request.offset).unwrap_or(usize::MAX));
    let worker_limit = worker_limit.max(1);
    let worker_count = thread::available_parallelism()
        .map(|count| count.get())
        .unwrap_or(4)
        .min(8)
        .min(files.len());
    let chunk_size = files.len().div_ceil(worker_count);
    let catalog = Arc::new(catalog.clone());
    let queries = Arc::new(queries.to_vec());
    let mut worker_request = request.clone();
    worker_request.offset = 0;
    worker_request.limit = worker_limit;
    let worker_request = Arc::new(worker_request);
    let (sender, receiver) = mpsc::channel();
    let mut handles = Vec::new();

    for (chunk_index, chunk) in files.chunks(chunk_size).enumerate() {
        let chunk = chunk.to_vec();
        let catalog = Arc::clone(&catalog);
        let queries = Arc::clone(&queries);
        let worker_request = Arc::clone(&worker_request);
        let sender = sender.clone();
        handles.push(thread::spawn(move || {
            let mut stats = queries
                .iter()
                .map(|_| SearchStats::default())
                .collect::<Vec<_>>();
            let mut sources = SourceReaders::default();
            let result = chunk.iter().try_for_each(|path| {
                scan_file(
                    path,
                    &catalog,
                    &worker_request,
                    &queries,
                    &mut stats,
                    &mut sources,
                )
            });
            let _ = sender.send((chunk_index, result.map(|_| stats)));
        }));
    }
    drop(sender);

    let mut parts = (0..handles.len())
        .map(|_| None)
        .collect::<Vec<Option<Vec<SearchStats>>>>();
    for (chunk_index, result) in receiver {
        parts[chunk_index] = Some(result?);
    }
    for handle in handles {
        if handle.join().is_err() {
            return Err(io::Error::other("history worker thread panicked"));
        }
    }

    let mut merged = queries
        .iter()
        .map(|_| SearchStats::default())
        .collect::<Vec<_>>();
    let mut candidate_hits = queries.iter().map(|_| Vec::new()).collect::<Vec<_>>();
    for part in parts.into_iter().flatten() {
        for ((target, candidates), source) in
            merged.iter_mut().zip(candidate_hits.iter_mut()).zip(part)
        {
            candidates.extend(source.returned.iter().cloned());
            merge_stats(target, source);
        }
    }
    for (target, candidates) in merged.iter_mut().zip(candidate_hits) {
        target.returned = search_page(candidates, request);
    }
    Ok(merged)
}

fn search_page(mut candidates: Vec<SearchHit>, request: &SearchRequest) -> Vec<SearchHit> {
    candidates.sort_by(|left, right| search_hit_order(left, right, request.newest_first));
    let start = usize::try_from(request.offset)
        .unwrap_or(usize::MAX)
        .min(candidates.len());
    candidates
        .into_iter()
        .skip(start)
        .take(request.limit)
        .collect()
}

fn candidate_limit(request: &SearchRequest) -> usize {
    usize::try_from(request.offset)
        .unwrap_or(usize::MAX)
        .saturating_add(request.limit)
        .max(1)
}

fn add_search_candidate(stats: &mut SearchStats, hit: SearchHit, limit: usize, newest_first: bool) {
    let position = stats
        .returned
        .binary_search_by(|current| search_hit_order(current, &hit, newest_first))
        .unwrap_or_else(|position| position);
    if position >= limit && stats.returned.len() >= limit {
        return;
    }
    stats.returned.insert(position, hit);
    if stats.returned.len() > limit {
        stats.returned.pop();
    }
}

fn merge_stats(target: &mut SearchStats, source: SearchStats) {
    target.scanned_bytes = target.scanned_bytes.saturating_add(source.scanned_bytes);
    target.scanned_files = target.scanned_files.saturating_add(source.scanned_files);
    target.matched_events = target.matched_events.saturating_add(source.matched_events);
    target.scanned_records = target
        .scanned_records
        .saturating_add(source.scanned_records);
    target.unreadable_records = target
        .unreadable_records
        .saturating_add(source.unreadable_records);
    target
        .unreachable_sources
        .extend(source.unreachable_sources);
    merge_counts(&mut target.facets.source, source.facets.source);
    merge_counts(&mut target.facets.session, source.facets.session);
    merge_counts(&mut target.facets.kind, source.facets.kind);
    merge_counts(&mut target.facets.sender, source.facets.sender);
    merge_counts(&mut target.facets.date, source.facets.date);
    for (date, source_bucket) in source.timeline {
        let target_bucket = target.timeline.entry(date).or_default();
        target_bucket.matched_events = target_bucket
            .matched_events
            .saturating_add(source_bucket.matched_events);
        merge_counts(&mut target_bucket.source, source_bucket.source);
        merge_counts(&mut target_bucket.session, source_bucket.session);
        merge_counts(&mut target_bucket.kind, source_bucket.kind);
        for sample in source_bucket.samples {
            let new_kind = target_bucket
                .sample_kinds
                .insert(sample.header.kind.clone());
            if target_bucket.samples.len() < HISTORY_SAMPLES_PER_DATE
                || (new_kind && target_bucket.samples.len() < HISTORY_SAMPLES_PER_DATE * 2)
            {
                target_bucket.samples.push(sample);
            }
        }
    }
}

fn merge_counts(target: &mut BTreeMap<String, u64>, source: BTreeMap<String, u64>) {
    for (key, value) in source {
        *target.entry(key).or_default() =
            target.get(&key).copied().unwrap_or(0).saturating_add(value);
    }
}

fn is_history_request(request: &SearchRequest) -> bool {
    request.operation == "history"
}

fn search_json(
    root: &Path,
    request: &SearchRequest,
    scope: &corpus::Scope,
    files: &[std::path::PathBuf],
    stats: &SearchStats,
    duration_ms: u64,
) -> io::Result<String> {
    let page_end = request.offset.saturating_add(stats.returned.len() as u64);
    let has_more = stats.matched_events > page_end;
    let coverage = coverage_stats(root, scope, files, request, stats)?;
    let disposition = page_disposition(&coverage, stats, request.offset, has_more);
    let mut output = json::Object::new();
    output
        .name("disposition", disposition)
        .name("mode", "literal_scan")
        .name("operation", operation(request, "search"))
        .name("search_scope", search_scope(request))
        .name("order", match_order(request))
        .text("query", &request.query)
        .name("normalization", normalization(request))
        .number("scanned_files", stats.scanned_files)
        .number("scanned_bytes", stats.scanned_bytes)
        .number("total_candidates", stats.matched_events)
        .number("returned", stats.returned.len() as u64)
        .number("duration_ms", duration_ms)
        .number("offset", request.offset);
    coverage.write_fields(&mut output);
    output
        .raw("applied_filters", &applied_filters_json(request))
        .boolean("truncated", has_more)
        .optional_number("next_offset", has_more.then_some(page_end))
        .raw("facets", &facets_json(&stats.facets))
        .raw(
            "matches",
            &hits_json(&stats.returned, request.offset_minutes),
        )
        .raw(
            "next_actions",
            &search_next_actions(
                root,
                request,
                page_end,
                has_more,
                &coverage,
                stats.matched_events,
            ),
        );
    let mut text = output.finish();
    text.push('\n');
    Ok(text)
}

fn page_disposition(
    coverage: &Coverage,
    stats: &SearchStats,
    offset: u64,
    has_more: bool,
) -> &'static str {
    if stats.matched_events == 0 {
        coverage.empty_disposition()
    } else if stats.returned.is_empty() && offset > 0 {
        "result_page_empty"
    } else if has_more {
        "result_page_truncated"
    } else {
        "ready"
    }
}

/// The result of several queries: what they share once, then one entry per query with what a
/// search for it alone would report about its matches.
fn many_json(
    root: &Path,
    request: &SearchRequest,
    queries: &[String],
    found: &ManyFound,
    duration_ms: u64,
) -> io::Result<String> {
    let first = found
        .stats
        .first()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "no query was given"))?;
    let coverage = coverage_stats(root, &found.scope, &found.files, request, first)?;
    let mut matched = false;
    let mut truncated = false;
    let results = queries
        .iter()
        .zip(&found.stats)
        .map(|(query, stats)| {
            let mut single = request.clone();
            single.query = query.clone();
            let page_end = request.offset.saturating_add(stats.returned.len() as u64);
            let has_more = stats.matched_events > page_end;
            matched |= stats.matched_events > 0;
            truncated |= has_more;
            if is_history_request(request) {
                return history_json(
                    root,
                    &single,
                    &found.scope,
                    &found.files,
                    stats,
                    duration_ms,
                )
                .map(|json| json.trim_end().to_string());
            }
            Ok(json::Object::new()
                .text("query", query)
                .name(
                    "disposition",
                    page_disposition(&coverage, stats, request.offset, has_more),
                )
                .number("total_candidates", stats.matched_events)
                .number("returned", stats.returned.len() as u64)
                .number("offset", request.offset)
                .boolean("truncated", has_more)
                .optional_number("next_offset", has_more.then_some(page_end))
                .raw("facets", &facets_json(&stats.facets))
                .raw(
                    "matches",
                    &hits_json(&stats.returned, request.offset_minutes),
                )
                .raw(
                    "next_actions",
                    &search_next_actions(
                        root,
                        &single,
                        page_end,
                        has_more,
                        &coverage,
                        stats.matched_events,
                    ),
                )
                .finish())
        })
        .collect::<io::Result<Vec<_>>>()?;
    let disposition = if !matched {
        coverage.empty_disposition()
    } else if is_history_request(request) {
        if coverage.incomplete_sources == 0 && coverage.unavailable_source_paths == 0 {
            "history_map_ready"
        } else {
            "history_map_partial"
        }
    } else if truncated {
        "result_page_truncated"
    } else {
        "ready"
    };
    let mut output = json::Object::new();
    output
        .name("disposition", disposition)
        .name(
            "mode",
            if is_history_request(request) {
                "literal_history_map"
            } else {
                "literal_scan"
            },
        )
        .name("operation", operation(request, "search"))
        .name("search_scope", search_scope(request))
        .name("order", match_order(request))
        .raw(
            "queries",
            &json::strings(queries.iter().map(String::as_str)),
        )
        .name("normalization", normalization(request))
        .number("scanned_files", first.scanned_files)
        .number("scanned_bytes", first.scanned_bytes)
        .number("duration_ms", duration_ms)
        .number("offset", request.offset);
    coverage.write_fields(&mut output);
    output
        .raw("applied_filters", &applied_filters_json(request))
        .raw("results", &json::array(results));
    let mut text = output.finish();
    text.push('\n');
    Ok(text)
}

fn operation<'a>(request: &'a SearchRequest, default: &'a str) -> &'a str {
    if request.operation.is_empty() {
        default
    } else {
        request.operation.as_str()
    }
}

fn history_json(
    root: &Path,
    request: &SearchRequest,
    scope: &corpus::Scope,
    files: &[std::path::PathBuf],
    stats: &SearchStats,
    duration_ms: u64,
) -> io::Result<String> {
    let coverage = coverage_stats(root, scope, files, request, stats)?;
    let page_end = request.offset.saturating_add(stats.returned.len() as u64);
    let has_more = stats.matched_events > page_end;
    let disposition = if stats.matched_events == 0 {
        coverage.empty_disposition()
    } else if coverage.incomplete_sources == 0 && coverage.unavailable_source_paths == 0 {
        "history_map_ready"
    } else {
        "history_map_partial"
    };
    let date_limit = if request.date_limit == 0 {
        HISTORY_MAP_DATE_LIMIT
    } else {
        request.date_limit.max(1)
    };
    let mut output = json::Object::new();
    output
        .name("disposition", disposition)
        .name("mode", "literal_history_map")
        .name("operation", operation(request, "history"))
        .name("search_scope", search_scope(request))
        .name("match_order", match_order(request))
        .name("date_order", "desc")
        .text("query", &request.query)
        .name("normalization", normalization(request));
    coverage.write_fields(&mut output);
    output
        .raw("applied_filters", &applied_filters_json(request))
        .number("scanned_files", stats.scanned_files)
        .number("scanned_bytes", stats.scanned_bytes)
        .number("total_candidates", stats.matched_events)
        .number("returned", stats.returned.len() as u64)
        .number("offset", request.offset)
        .number("duration_ms", duration_ms)
        .boolean("truncated", has_more)
        .optional_number("next_offset", has_more.then_some(page_end))
        .raw(
            "map",
            &history_map_json(stats, request.date_offset, date_limit),
        )
        .raw("facets", &facets_json(&stats.facets))
        .raw(
            "matches",
            &hits_json(&stats.returned, request.offset_minutes),
        )
        .raw(
            "next_actions",
            &history_next_actions(
                root,
                request,
                page_end,
                has_more,
                DatePage {
                    timeline: &stats.timeline,
                    offset: request.date_offset,
                    limit: date_limit,
                },
                &coverage,
                stats.matched_events,
            ),
        );
    let mut text = output.finish();
    text.push('\n');
    Ok(text)
}

fn history_map_json(stats: &SearchStats, date_offset: u64, date_limit: usize) -> String {
    let mut dates = stats.timeline.iter().collect::<Vec<_>>();
    dates.sort_by(|(left, _), (right, _)| history_date_order(left, right));
    let start = usize::try_from(date_offset)
        .unwrap_or(usize::MAX)
        .min(dates.len());
    let selected = dates
        .into_iter()
        .skip(start)
        .take(date_limit)
        .collect::<Vec<_>>();
    let page_end = date_offset.saturating_add(selected.len() as u64);
    let truncated = page_end < stats.timeline.len() as u64;
    let returned = selected.len() as u64;
    let timeline = selected.into_iter().map(|(date, bucket)| {
        json::Object::new()
            .name("date", date)
            .number("matched_events", bucket.matched_events)
            .number("distinct_sources", bucket.source.len() as u64)
            .number("distinct_sessions", bucket.session.len() as u64)
            .raw(
                "source_counts",
                &facet_json(&bucket.source, HISTORY_MAP_FACET_LIMIT),
            )
            .raw(
                "session_counts",
                &facet_json(&bucket.session, HISTORY_MAP_FACET_LIMIT),
            )
            .raw("kinds", &facet_json(&bucket.kind, HISTORY_MAP_FACET_LIMIT))
            .finish()
    });
    json::Object::new()
        .number("source_count", stats.facets.source.len() as u64)
        .number("session_count", stats.facets.session.len() as u64)
        .number("date_count", stats.timeline.len() as u64)
        .number("returned_dates", returned)
        .number("date_offset", date_offset)
        .number("date_limit", date_limit as u64)
        .boolean("truncated", truncated)
        .optional_number("next_date_offset", truncated.then_some(page_end))
        .number("kind_count", stats.facets.kind.len() as u64)
        .raw("timeline", &json::array(timeline))
        .finish()
}

fn history_date_order(left: &str, right: &str) -> Ordering {
    match (left == "undated", right == "undated") {
        (true, true) => Ordering::Equal,
        (true, false) => Ordering::Greater,
        (false, true) => Ordering::Less,
        (false, false) => right.cmp(left),
    }
}

struct DatePage<'a> {
    timeline: &'a BTreeMap<String, TimelineBucket>,
    offset: u64,
    limit: usize,
}

fn history_next_actions(
    root: &Path,
    request: &SearchRequest,
    next_offset: u64,
    has_more: bool,
    dates: DatePage<'_>,
    coverage: &Coverage,
    matched_events: u64,
) -> String {
    let DatePage {
        timeline,
        offset: date_offset,
        limit: date_limit,
    } = dates;
    let map_has_more = date_offset.saturating_add(date_limit as u64) < timeline.len() as u64;
    let mut actions = Vec::new();
    let mut buckets = timeline.iter().collect::<Vec<_>>();
    buckets.sort_by(|(left_date, left), (right_date, right)| {
        right
            .matched_events
            .cmp(&left.matched_events)
            .then_with(|| left_date.cmp(right_date))
    });
    for (date, bucket) in buckets.into_iter().take(HISTORY_NEXT_ACTION_LIMIT) {
        if date == "undated" {
            continue;
        }
        actions.push(
            json::Object::new()
                .name("action", "search")
                .text("query", &request.query)
                .name("from", date)
                .name("to", date)
                .number("limit", request.limit as u64)
                .raw(
                    "request",
                    &search_request_json(root, request, 0, Some((date, date)), 0),
                )
                .number("matched_events", bucket.matched_events)
                .finish(),
        );
    }
    if has_more {
        actions.push(
            json::Object::new()
                .name("action", "history")
                .text("query", &request.query)
                .number("offset", next_offset)
                .number("limit", request.limit as u64)
                .raw(
                    "request",
                    &search_request_json(root, request, next_offset, None, request.date_offset),
                )
                .finish(),
        );
    }
    if map_has_more {
        let next_date_offset = date_offset.saturating_add(date_limit as u64);
        actions.push(
            json::Object::new()
                .name("action", "history")
                .raw(
                    "request",
                    &search_request_json(root, request, request.offset, None, next_date_offset),
                )
                .number("date_offset", next_date_offset)
                .number("date_limit", date_limit as u64)
                .finish(),
        );
    }
    actions.extend(recovery_actions(root, request, coverage, matched_events));
    json::array(actions)
}

fn applied_filters_json(request: &SearchRequest) -> String {
    json::Object::new()
        .optional("session", request.session.as_deref())
        .optional("source_id", request.source_id.as_deref())
        .optional("cwd", request.cwd.as_deref())
        .optional("role", request.role.as_deref())
        .optional("kind", request.kind.as_deref())
        .optional("sender", request.sender.as_deref())
        .optional("from", request.from.as_deref())
        .optional("to", request.to.as_deref())
        .finish()
}

fn match_order(request: &SearchRequest) -> &'static str {
    if request.newest_first {
        "desc"
    } else {
        "asc"
    }
}

fn normalization(request: &SearchRequest) -> &'static str {
    if request.fold_ascii_case {
        "ascii_case_folded"
    } else {
        "none"
    }
}

fn search_scope(request: &SearchRequest) -> &'static str {
    if request.raw {
        "source_records"
    } else {
        "compact_corpus_body"
    }
}

fn recovery_actions(
    root: &Path,
    request: &SearchRequest,
    coverage: &Coverage,
    matched_events: u64,
) -> Vec<String> {
    let mut actions = Vec::new();
    if coverage.stale_sources > 0 || coverage.unreadable_records > 0 {
        actions.push(
            json::Object::new()
                .name("action", "sync")
                .raw("request", &sync_request_json(root))
                .number("unscanned_source_bytes", coverage.unscanned_source_bytes)
                .finish(),
        );
    }
    if matched_events == 0 && !request.raw {
        let mut raw_request = request.clone();
        raw_request.raw = true;
        raw_request.offset = 0;
        actions.push(
            json::Object::new()
                .name("action", operation(request, "search"))
                .raw(
                    "request",
                    &search_request_json(root, &raw_request, 0, None, 0),
                )
                .finish(),
        );
    }
    actions
}

fn sync_request_json(root: &Path) -> String {
    json::Object::new()
        .name("corpus", &root.to_string_lossy())
        .finish()
}

fn search_next_actions(
    root: &Path,
    request: &SearchRequest,
    next_offset: u64,
    has_more: bool,
    coverage: &Coverage,
    matched_events: u64,
) -> String {
    let mut actions = Vec::new();
    if has_more {
        actions.push(
            json::Object::new()
                .name("action", "search")
                .raw(
                    "request",
                    &search_request_json(root, request, next_offset, None, request.date_offset),
                )
                .finish(),
        );
    }
    actions.extend(recovery_actions(root, request, coverage, matched_events));
    json::array(actions)
}

fn search_request_json(
    root: &Path,
    request: &SearchRequest,
    offset: u64,
    range_override: Option<(&str, &str)>,
    date_offset: u64,
) -> String {
    let (from, to) = range_override
        .map(|(from, to)| {
            // A date bucket narrows the range; retain any tighter timestamp bounds.
            let from = request
                .from
                .as_deref()
                .filter(|bound| {
                    time::local_date(bound, request.offset_minutes)
                        .is_some_and(|day| day.as_str() >= from)
                })
                .unwrap_or(from);
            let to = request
                .to
                .as_deref()
                .filter(|bound| {
                    time::local_date(bound, request.offset_minutes)
                        .is_some_and(|day| day.as_str() <= to)
                })
                .unwrap_or(to);
            (Some(from), Some(to))
        })
        .unwrap_or((request.from.as_deref(), request.to.as_deref()));
    json::Object::new()
        .name("corpus", &root.to_string_lossy())
        .text("query", &request.query)
        .number("limit", request.limit as u64)
        .number("offset", offset)
        .optional("source_id", request.source_id.as_deref())
        .optional("session", request.session.as_deref())
        .optional("cwd", request.cwd.as_deref())
        .optional("role", request.role.as_deref())
        .optional("kind", request.kind.as_deref())
        .optional("sender", request.sender.as_deref())
        .optional("from", from)
        .optional("to", to)
        .number("date_limit", request.date_limit as u64)
        .number("date_offset", date_offset)
        .boolean("raw", request.raw)
        .boolean("ignore_case", request.fold_ascii_case)
        .name("order", match_order(request))
        .finish()
}

fn timeline_next_action(root: &Path, request: &TimelineRequest, date: &str) -> String {
    json::Object::new()
        .name("action", "timeline")
        .name("date", date)
        .number("limit", request.limit as u64)
        .raw(
            "request",
            &timeline_request_json(root, request, Some(date), 0),
        )
        .finish()
}

fn timeline_request_json(
    root: &Path,
    request: &TimelineRequest,
    date: Option<&str>,
    offset: u64,
) -> String {
    json::Object::new()
        .name("corpus", &root.to_string_lossy())
        .optional("date", date.or(request.date.as_deref()))
        .optional("from", request.from.as_deref())
        .optional("to", request.to.as_deref())
        .optional("source_id", request.source_id.as_deref())
        .optional("session", request.session.as_deref())
        .optional("role", request.role.as_deref())
        .optional("kind", request.kind.as_deref())
        .optional("sender", request.sender.as_deref())
        .number("limit", request.limit as u64)
        .number("offset", offset)
        .name("order", request.order.as_str())
        .finish()
}

fn hits_json(hits: &[SearchHit], offset_minutes: i64) -> String {
    json::array(hits.iter().map(|hit| hit_json(hit, offset_minutes)))
}

/// The bytes a record and its neighbours take in their log, as the corpus placed them.
struct Span {
    byte_start: u64,
    byte_len: u64,
    records: u64,
    /// The line of the first record, when the corpus holds the one named.
    line: Option<u64>,
}

fn neighbouring_span(
    root: &Path,
    source_id: &str,
    byte_start: u64,
    byte_len: u64,
    before: usize,
    after: usize,
) -> io::Result<Span> {
    let mut preceding: std::collections::VecDeque<(u64, u64, u64)> = Default::default();
    let mut anchor_seen = false;
    let mut anchor_line = None;
    let mut following = Vec::new();
    let mut included = 0u64;
    'segments: for path in corpus::source_files(root, source_id)? {
        let file = File::open(&path)?;
        let mut reader = BufReader::with_capacity(SEARCH_BUFFER_SIZE, file);
        let mut header_line = Vec::new();
        loop {
            header_line.clear();
            if reader.read_until(b'\n', &mut header_line)? == 0 {
                break;
            }
            let header = parse_event_header_checked(&path, &header_line)?;
            skip_body(&mut reader, header.body_len)?;
            let mut separator = [0u8; 1];
            reader.read_exact(&mut separator)?;
            if header.source_id != source_id {
                continue;
            }
            let bounds = (header.byte_start, header.byte_len, header.line);
            if anchor_seen {
                if following.len() < after {
                    following.push(bounds);
                }
            } else if header.byte_start == byte_start {
                anchor_seen = true;
                anchor_line = Some(header.line);
            } else if before > 0 {
                if preceding.len() == before {
                    preceding.pop_front();
                }
                preceding.push_back(bounds);
            }
            if anchor_seen && following.len() >= after {
                break 'segments;
            }
        }
    }
    let mut start = byte_start;
    let mut end = byte_start.saturating_add(byte_len);
    // The span opens on its first record: the earliest one kept before the anchor.
    let line = preceding.front().map(|(_, _, line)| *line).or(anchor_line);
    if anchor_seen {
        included += 1;
        for (position, length, _) in preceding.iter().chain(following.iter()) {
            included += 1;
            start = start.min(*position);
            end = end.max(position.saturating_add(*length));
        }
    }
    Ok(Span {
        byte_start: start,
        byte_len: end.saturating_sub(start),
        records: included,
        line,
    })
}

pub fn context(
    root: &Path,
    source_id: &str,
    byte_start: u64,
    byte_len: u64,
    before: usize,
    after: usize,
    text_format: bool,
) -> io::Result<()> {
    let catalog = corpus::source_catalog(root)?;
    let entry = catalog.get(source_id).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            format!("source_id not found in catalog: {}", source_id),
        )
    })?;
    let (file, freshness) = corpus::open_context_log(entry);
    if freshness == corpus::Freshness::Unreachable {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("{}: the log of {} cannot be read", entry.path, source_id),
        ));
    }
    let (byte_start, byte_len, neighbours, line) = if before == 0 && after == 0 {
        (byte_start, byte_len, 1, None)
    } else {
        let span = neighbouring_span(root, source_id, byte_start, byte_len, before, after)?;
        (span.byte_start, span.byte_len, span.records, span.line)
    };
    let observed = match &file {
        Some(file) => file.metadata().ok(),
        None => std::fs::metadata(&entry.path).ok(),
    };
    // The size of the JSONL, which for a compressed log is not the size of its file.
    let observed_size = freshness.observed_size(entry);
    let observed_modified_ms = observed
        .as_ref()
        .and_then(|metadata| metadata.modified().ok())
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|duration| duration.as_millis().min(u128::from(u64::MAX)) as u64)
        .unwrap_or(0);
    // A log that was replaced or rewritten holds other records at these bytes now: they are
    // not returned as the record the reference names.
    let read = match file {
        Some(file) => Some(read_range(file, byte_start, byte_len, observed_size)?),
        None => None,
    };
    let view = match &read {
        Some((prior_hash, bytes)) => crate::context_text::verified_view(
            root,
            source_id,
            byte_start,
            bytes,
            text_format,
            *prior_hash,
        )?,
        None => None,
    };
    let rewritten = read.is_some() && view.is_none();
    let read = read.filter(|_| !rewritten).map(|(_, bytes)| bytes);
    if text_format {
        let mut text = format!(
            "# ebira context: {source_id} @{byte_start}+{byte_len}\n# source_freshness: {}\n",
            freshness.as_str()
        );
        match view {
            Some(rendered) => text.push_str(&rendered),
            None if rewritten => text.push_str(&format!(
                "# source_changed_since_projection: the log was rewritten where this record was; run `ebira sync --rebuild-source {}` and find a new source_ref\n",
                entry.path
            )),
            None => text.push_str("# source_changed_since_projection: sync and find a new source_ref before reading this record\n"),
        }
        return output::write(&text);
    }
    let next_actions = if read.is_some() {
        Vec::new()
    } else if rewritten {
        vec![json::Object::new()
            .name("action", "sync")
            .raw(
                "request",
                &json::Object::new()
                    .name("corpus", &root.to_string_lossy())
                    .raw("rebuild_source", &json::strings([entry.path.as_str()]))
                    .finish(),
            )
            .finish()]
    } else {
        vec![json::Object::new()
            .name("action", "sync")
            .raw("request", &sync_request_json(root))
            .finish()]
    };
    let state = |size: u64, modified_ms: u64| {
        json::Object::new()
            .number("size", size)
            .number("modified_ms", modified_ms)
            .finish()
    };
    output::write_line(
        &json::Object::new()
            .name(
                "disposition",
                if read.is_some() {
                    "ready"
                } else {
                    "source_changed_since_projection"
                },
            )
            .name("mode", "source_context")
            .raw(
                "source_ref",
                &json::source_ref(source_id, &entry.path, line, byte_start, byte_len),
            )
            .name("source_freshness", freshness.as_str())
            .number("records", if read.is_some() { neighbours } else { 0 })
            .boolean(
                "closes_on_record",
                read.as_ref()
                    .is_some_and(|bytes| bytes.last() == Some(&b'\n')),
            )
            .raw("source_recorded", &state(entry.size, entry.modified_ms))
            .raw(
                "source_observed",
                &state(observed_size, observed_modified_ms),
            )
            .raw(
                "raw",
                &json::or_null(
                    read.as_ref()
                        .map(|bytes| json::string(&String::from_utf8_lossy(bytes))),
                ),
            )
            .raw("next_actions", &json::array(next_actions))
            .finish(),
    )
}

/// The bytes of a log from `byte_start`, `byte_len` of them, within the log and the context
/// bound.
fn read_range(
    mut file: LogFile,
    byte_start: u64,
    byte_len: u64,
    source_size: u64,
) -> io::Result<(u64, Vec<u8>)> {
    let byte_end = byte_start.checked_add(byte_len).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "source context range overflows",
        )
    })?;
    if byte_end > source_size {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "source context range ends at {} but source size is {}",
                byte_end, source_size
            ),
        ));
    }
    if byte_len > MAX_CONTEXT_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "source context range exceeds {} bytes; request smaller chunks",
                MAX_CONTEXT_BYTES
            ),
        ));
    }
    let prior_hash = corpus::hash_prefix(&mut file, byte_start)?;
    let length = usize::try_from(byte_len).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "source byte length is too large for this process",
        )
    })?;
    let mut bytes = vec![0; length];
    file.read_exact(&mut bytes)?;
    Ok((prior_hash, bytes))
}

/// What a record holds of one query: the field and the quoted text, either of which a raw
/// scan may not name.
type BodyMatch = Option<(Option<String>, Option<String>)>;

/// Scans one segment file for every query in `queries` (folded already), adding each query's
/// matches to its entry in `stats`. A raw scan takes one query.
fn scan_file(
    path: &Path,
    catalog: &BTreeMap<String, SourceEntry>,
    request: &SearchRequest,
    queries: &[String],
    stats: &mut [SearchStats],
    sources: &mut SourceReaders,
) -> io::Result<()> {
    let metadata = path.metadata()?;
    for query_stats in stats.iter_mut() {
        query_stats.scanned_files += 1;
        query_stats.scanned_bytes = query_stats.scanned_bytes.saturating_add(metadata.len());
    }
    let file = File::open(path)?;
    let mut reader = BufReader::with_capacity(SEARCH_BUFFER_SIZE, file);
    let mut header_line = Vec::new();
    let longest = queries.iter().map(String::len).max().unwrap_or(0);
    let mut workspace = ScanWorkspace::new(longest, request.fold_ascii_case);
    let mut matches: Vec<BodyMatch> = Vec::with_capacity(queries.len());
    let has_filters = request_has_filters(request) || request.raw;
    let sender = request.sender.as_deref().map(format::encode_token);
    loop {
        header_line.clear();
        let read = reader.read_until(b'\n', &mut header_line)?;
        if read == 0 {
            break;
        }
        // Most events are another sender's: they are passed over without parsing the header.
        let sender_matches = sender
            .as_deref()
            .is_none_or(|sender| format::header_sender(&header_line) == Some(sender.as_bytes()));
        let parsed_header = if has_filters && sender_matches {
            Some(parse_event_header_checked(path, &header_line)?)
        } else {
            None
        };
        let body_len = match parsed_header.as_ref() {
            Some(header) => header.body_len,
            None => format::header_body_len(&header_line).map_err(|error| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("{}: {}", path.display(), error),
                )
            })?,
        };
        let eligible = sender_matches
            && parsed_header
                .as_ref()
                .map(|header| matches_filters(header, request))
                .unwrap_or(true);
        matches.clear();
        if !eligible {
            workspace.overlap.clear();
            skip_body(&mut reader, body_len)?;
        } else if request.raw {
            workspace.overlap.clear();
            skip_body(&mut reader, body_len)?;
            let header = parsed_header
                .as_ref()
                .expect("a raw scan parses every header");
            let snippet = scan_source_record(
                header,
                catalog,
                queries[0].as_bytes(),
                &mut workspace,
                &mut stats[0],
                sources,
            )?;
            matches.push(snippet.map(|snippet| (None, Some(snippet))));
        } else {
            scan_values(&mut reader, body_len, queries, &mut workspace, &mut matches)?;
        }
        if matches.iter().any(Option::is_some) {
            let header = match parsed_header {
                Some(header) => header,
                None => parse_event_header_checked(path, &header_line)?,
            };
            let source_path = catalog
                .get(&header.source_id)
                .map(|entry| entry.path.clone())
                .unwrap_or_default();
            let instant = time::instant(&header.timestamp, request.offset_minutes);
            let date = time::date_bucket(&header.timestamp, request.offset_minutes);
            for (query_stats, found) in stats.iter_mut().zip(matches.drain(..)) {
                let Some((field, snippet)) = found else {
                    continue;
                };
                let hit = SearchHit {
                    instant,
                    header: header.clone(),
                    source_path: source_path.clone(),
                    field,
                    snippet,
                };
                add_match(query_stats, request, hit, &date);
            }
        }
        let mut separator = [0u8; 1];
        reader.read_exact(&mut separator)?;
        if separator[0] != b'\n' {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("{}: missing event separator", path.display()),
            ));
        }
    }
    Ok(())
}

/// Counts a matched record in one query's statistics and keeps it if it is on the page.
fn add_match(stats: &mut SearchStats, request: &SearchRequest, hit: SearchHit, date: &str) {
    stats.matched_events += 1;
    let header = &hit.header;
    *stats
        .facets
        .source
        .entry(header.source_id.clone())
        .or_default() += 1;
    *stats
        .facets
        .session
        .entry(header.session.clone())
        .or_default() += 1;
    *stats.facets.kind.entry(header.kind.clone()).or_default() += 1;
    *stats
        .facets
        .sender
        .entry(header.sender.clone())
        .or_default() += 1;
    *stats.facets.date.entry(date.to_string()).or_default() += 1;
    if is_history_request(request) {
        let bucket = stats.timeline.entry(date.to_string()).or_default();
        bucket.matched_events += 1;
        *bucket
            .source
            .entry(hit.header.source_id.clone())
            .or_default() += 1;
        *bucket
            .session
            .entry(hit.header.session.clone())
            .or_default() += 1;
        *bucket.kind.entry(hit.header.kind.clone()).or_default() += 1;
        let new_kind = bucket.sample_kinds.insert(hit.header.kind.clone());
        if bucket.samples.len() < HISTORY_SAMPLES_PER_DATE
            || (new_kind && bucket.samples.len() < HISTORY_SAMPLES_PER_DATE * 2)
        {
            bucket.samples.push(hit.clone());
        }
    }
    add_search_candidate(stats, hit, candidate_limit(request), request.newest_first);
}

fn scan_source_record(
    header: &EventHeader,
    catalog: &BTreeMap<String, SourceEntry>,
    query: &[u8],
    workspace: &mut ScanWorkspace,
    stats: &mut SearchStats,
    sources: &mut SourceReaders,
) -> io::Result<Option<String>> {
    let Some(file) = sources.get(&header.source_id, catalog) else {
        stats.unreachable_sources.insert(header.source_id.clone());
        stats.unreadable_records += 1;
        return Ok(None);
    };
    if file.seek(SeekFrom::Start(header.byte_start)).is_err() {
        stats.unreadable_records += 1;
        return Ok(None);
    }
    workspace.overlap.clear();
    match scan_bytes(file, header.byte_len, query, workspace) {
        Ok((_, raw_hash)) if raw_hash != header.raw_hash => {
            // A rewrite followed by an append looks like ordinary growth to stat().
            // Never attribute the new bytes to the old record's sender and time.
            stats.unreadable_records += 1;
            stats.unreachable_sources.insert(header.source_id.clone());
            Ok(None)
        }
        Ok((matched, _)) => {
            stats.scanned_records += 1;
            stats.scanned_bytes = stats.scanned_bytes.saturating_add(header.byte_len);
            Ok(matched)
        }
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => {
            stats.unreadable_records += 1;
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

fn request_has_filters(request: &SearchRequest) -> bool {
    request.source_id.is_some()
        || request.session.is_some()
        || request.cwd.is_some()
        || request.role.is_some()
        || request.kind.is_some()
        || request.sender.is_some()
        || request.from.is_some()
        || request.to.is_some()
}

struct Coverage {
    corpus_sources: u64,
    incomplete_sources: u64,
    output_bounded_sources: u64,
    unreachable_sources: u64,
    unavailable_source_paths: u64,
    unreadable_records: u64,
    stale_sources: u64,
    synced_through_ms: Option<u64>,
    unscanned_source_bytes: u64,
    scanned_records: u64,
    raw: bool,
    offset_minutes: i64,
}

impl Coverage {
    fn absence_settled_through_ms(&self) -> Option<u64> {
        if self.raw
            && self.incomplete_sources == 0
            && self.unreachable_sources == 0
            && self.unavailable_source_paths == 0
            && self.unreadable_records == 0
        {
            self.synced_through_ms
        } else {
            None
        }
    }

    fn disposition(&self) -> &'static str {
        if self.raw {
            if self.absence_settled_through_ms().is_some() {
                "source_records_scanned"
            } else {
                "source_records_partially_scanned"
            }
        } else if self.unavailable_source_paths > 0 {
            "projection_source_paths_unavailable"
        } else if self.stale_sources > 0 {
            "projection_behind_source"
        } else if self.incomplete_sources > 0 {
            "projection_partially_scanned"
        } else if self.output_bounded_sources > 0 {
            "projection_scanned_output_bounded"
        } else {
            "projection_scanned"
        }
    }

    fn empty_disposition(&self) -> &'static str {
        if self.raw {
            if self.absence_settled_through_ms().is_some() {
                "no_match_in_source_records"
            } else {
                "no_match_partial_source_scan"
            }
        } else {
            "no_match_in_projection"
        }
    }

    fn write_fields(&self, output: &mut json::Object) {
        let render = |instant: u64| time::rfc3339_from_unix_ms(instant as i64, self.offset_minutes);
        output
            .number("corpus_sources", self.corpus_sources)
            .number("incomplete_sources", self.incomplete_sources)
            .number("output_bounded_sources", self.output_bounded_sources)
            .number("unreachable_sources", self.unreachable_sources)
            .number("unavailable_source_paths", self.unavailable_source_paths)
            .number("unreadable_records", self.unreadable_records)
            .number("stale_sources", self.stale_sources)
            .number("unscanned_source_bytes", self.unscanned_source_bytes);
        if self.raw {
            output.number("scanned_records", self.scanned_records);
        }
        output
            .name("coverage_disposition", self.disposition())
            .optional(
                "synced_through",
                self.synced_through_ms.map(render).as_deref(),
            )
            .optional(
                "absence_settled_through",
                self.absence_settled_through_ms().map(render).as_deref(),
            );
    }
}

fn coverage_stats(
    root: &Path,
    scope: &corpus::Scope,
    files: &[std::path::PathBuf],
    request: &SearchRequest,
    stats: &SearchStats,
) -> io::Result<Coverage> {
    let available = files
        .iter()
        .filter_map(|path| corpus_source_id(path))
        .collect::<BTreeSet<_>>();
    let mut coverage = Coverage {
        corpus_sources: 0,
        incomplete_sources: 0,
        output_bounded_sources: 0,
        unreachable_sources: 0,
        unavailable_source_paths: 0,
        unreadable_records: stats.unreadable_records,
        stale_sources: 0,
        unscanned_source_bytes: 0,
        synced_through_ms: None,
        scanned_records: stats.scanned_records,
        raw: request.raw,
        offset_minutes: request.offset_minutes,
    };
    let mut unreachable = stats.unreachable_sources.clone();
    let availability = corpus::source_availability(root)?;
    for entry in availability.entries {
        if !corpus::source_path_is_unavailable(&entry) {
            continue;
        }
        if !scope.whole && !scope.contains(&entry.source_id) {
            continue;
        }
        coverage.unavailable_source_paths += 1;
        if !entry.source_id.is_empty() {
            unreachable.insert(entry.source_id);
        }
    }
    let staleness = corpus::Staleness::of(scope.sources.iter().copied());
    for entry in &scope.sources {
        coverage.corpus_sources += 1;
        coverage.synced_through_ms = Some(match coverage.synced_through_ms {
            Some(current) => current.min(entry.synced_at_ms),
            None => entry.synced_at_ms,
        });
        if entry.output_preview > 0 {
            coverage.output_bounded_sources += 1;
        }
        let incomplete = !available.contains(&entry.source_id)
            || !corpus::source_is_complete(entry)
            || !corpus::source_projection_complete(entry, files)?;
        if incomplete {
            coverage.incomplete_sources += 1;
        }
    }
    coverage.stale_sources = staleness.stale_sources;
    coverage.unscanned_source_bytes = staleness.unscanned_source_bytes;
    unreachable.extend(staleness.unreachable);
    coverage.unreachable_sources = unreachable.len() as u64;
    Ok(coverage)
}

fn corpus_source_id(path: &Path) -> Option<String> {
    let name = path.file_name()?.to_str()?;
    let stem = name.strip_suffix(".corpus")?;
    Some(stem.split("--").next().unwrap_or(stem).to_string())
}

fn parse_event_header_checked(path: &Path, line: &[u8]) -> io::Result<EventHeader> {
    parse_event_header(line).map_err(|error| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{}: {}", path.display(), error),
        )
    })
}

fn matches_filters(header: &EventHeader, request: &SearchRequest) -> bool {
    if let Some(source_id) = request.source_id.as_deref() {
        if header.source_id != source_id {
            return false;
        }
    }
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
    if let Some(role) = request.role.as_deref() {
        if header.role != role {
            return false;
        }
    }
    if let Some(kind) = request.kind.as_deref() {
        if header.kind != kind {
            return false;
        }
    }
    if let Some(sender) = request.sender.as_deref() {
        if header.sender != sender {
            return false;
        }
    }
    request
        .range
        .contains(&header.timestamp, request.offset_minutes)
}

/// Reads a corpus body and finds each query in the values of its fields, never in the paths and
/// lengths that frame them. For each query, `matches` gets the path of the first field that
/// holds it and the text of that value around it, in the order of `queries`.
fn scan_values<R: Read>(
    reader: &mut R,
    body_len: u64,
    queries: &[String],
    workspace: &mut ScanWorkspace,
    matches: &mut Vec<BodyMatch>,
) -> io::Result<()> {
    let ScanWorkspace {
        body,
        folded,
        fold_ascii_case,
        ..
    } = workspace;
    read_whole(reader, body_len, body)?;
    matches.clear();
    matches.resize(queries.len(), None);
    // Folding ASCII letters moves no byte, so the folded body frames the same fields.
    let searched: &[u8] = if *fold_ascii_case {
        folded.clear();
        folded.extend(body.iter().map(u8::to_ascii_lowercase));
        folded
    } else {
        body
    };
    let mut missing = queries.len();
    let fields = format::body_field_slices(body).zip(format::body_field_slices(searched));
    for ((path, value), (_, haystack)) in fields {
        let text = std::str::from_utf8(haystack).ok();
        for (query, found) in queries.iter().zip(matches.iter_mut()) {
            if found.is_some() {
                continue;
            }
            if let Some(position) = find_text(haystack, text, query) {
                *found = Some((
                    Some(String::from_utf8_lossy(path).into_owned()),
                    Some(text_around(value, position, query.len())),
                ));
                missing -= 1;
            }
        }
        if missing == 0 {
            break;
        }
    }
    Ok(())
}

/// Where `query` first occurs in a value. A corpus value is UTF-8, and the standard string
/// search skips through text that cannot hold the query much faster than a byte-by-byte
/// comparison; other bytes are compared one position at a time.
fn find_text(value: &[u8], text: Option<&str>, query: &str) -> Option<usize> {
    match text {
        Some(text) if text.contains(query) => text.find(query),
        Some(_) => None,
        None => find_bytes(value, query.as_bytes()),
    }
}

/// Up to `SNIPPET_CONTEXT_BYTES` on each side of a match, on character boundaries.
fn text_around(value: &[u8], position: usize, length: usize) -> String {
    let mut start = position.saturating_sub(SNIPPET_CONTEXT_BYTES);
    while start > 0 && value[start] & 0xC0 == 0x80 {
        start -= 1;
    }
    let mut end = position
        .saturating_add(length)
        .saturating_add(SNIPPET_CONTEXT_BYTES)
        .min(value.len());
    while end < value.len() && value[end] & 0xC0 == 0x80 {
        end += 1;
    }
    String::from_utf8_lossy(&value[start..end]).into_owned()
}

/// The start of a body's values, joined by newlines and cut at `limit` bytes, marked when cut;
/// none when the record holds no text.
fn values_head(body: &[u8], limit: usize) -> Option<String> {
    let mut head = Vec::new();
    let mut cut = false;
    for (_, value) in format::body_field_slices(body) {
        if !head.is_empty() {
            head.push(b'\n');
        }
        head.extend_from_slice(value);
        if head.len() > limit {
            cut = true;
            break;
        }
    }
    if head.iter().all(u8::is_ascii_whitespace) {
        return None;
    }
    let mut end = head.len().min(limit);
    while end > 0 && end < head.len() && head[end] & 0xC0 == 0x80 {
        end -= 1;
    }
    let mut text = String::from_utf8_lossy(&head[..end]).into_owned();
    if cut {
        text.push_str(crate::core::PROJECTION_BOUND_MARKER);
    }
    Some(text)
}

/// Reads a body of `body_len` bytes into `body`, reusing its capacity.
fn read_whole<R: Read>(reader: &mut R, body_len: u64, body: &mut Vec<u8>) -> io::Result<()> {
    body.clear();
    let read = reader.take(body_len).read_to_end(body)?;
    if read as u64 != body_len {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "corpus body ended before body_len",
        ));
    }
    Ok(())
}

/// Finds `query` anywhere in `body_len` bytes, read in chunks: the original records of a raw
/// search, which are JSON rather than corpus fields.
fn scan_bytes<R: Read>(
    reader: &mut R,
    body_len: u64,
    query: &[u8],
    workspace: &mut ScanWorkspace,
) -> io::Result<(Option<String>, u64)> {
    let mut hash = corpus::FNV_OFFSET;
    let mut remaining = body_len;
    let overlap_len = query.len().saturating_sub(1);
    let chunk_size = BODY_CHUNK_SIZE.max(query.len());
    let mut matched = None;
    while remaining > 0 {
        let chunk_len = usize::try_from(remaining.min(chunk_size as u64)).unwrap_or(chunk_size);
        reader.read_exact(&mut workspace.chunk[..chunk_len])?;
        hash = corpus::extend_hash(hash, &workspace.chunk[..chunk_len]);
        remaining -= chunk_len as u64;
        if matched.is_none() {
            workspace.combined.clear();
            workspace.combined.extend_from_slice(&workspace.overlap);
            workspace
                .combined
                .extend_from_slice(&workspace.chunk[..chunk_len]);
            if let Some(position) = find_bytes(workspace.haystack(), query) {
                let start = position.saturating_sub(120);
                let end = workspace
                    .combined
                    .len()
                    .min(position.saturating_add(query.len()).saturating_add(120));
                matched =
                    Some(String::from_utf8_lossy(&workspace.combined[start..end]).into_owned());
            }
            if overlap_len > 0 {
                let keep = overlap_len.min(workspace.combined.len());
                workspace.overlap.clear();
                workspace
                    .overlap
                    .extend_from_slice(&workspace.combined[workspace.combined.len() - keep..]);
            }
        }
    }
    Ok((matched, hash))
}

fn skip_body<R: Read>(reader: &mut R, body_len: u64) -> io::Result<()> {
    let mut limited = reader.take(body_len);
    io::copy(&mut limited, &mut io::sink())?;
    if limited.limit() != 0 {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "corpus body ended before body_len",
        ));
    }
    Ok(())
}

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() {
        return Some(0);
    }
    if needle.len() > haystack.len() {
        return None;
    }
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn hit_json(hit: &SearchHit, offset_minutes: i64) -> String {
    hit_json_with_snippet_state(hit, None, offset_minutes)
}

fn timeline_map_hit_json(hit: &SearchHit, offset_minutes: i64) -> String {
    hit_json_with_snippet_state(hit, Some("not_loaded_in_map"), offset_minutes)
}

fn hit_json_with_snippet_state(
    hit: &SearchHit,
    snippet_state: Option<&str>,
    offset_minutes: i64,
) -> String {
    let header = &hit.header;
    let mut output = json::Object::new();
    output
        .name(
            "event_id",
            &format!("{}:{}", header.source_id, header.event_index),
        )
        .raw(
            "source_ref",
            &json::source_ref(
                &header.source_id,
                &hit.source_path,
                Some(header.line),
                header.byte_start,
                header.byte_len,
            ),
        )
        .name("session", &header.session)
        .name("turn", &header.turn)
        .name("kind", &header.kind)
        .name("role", &header.role)
        .name("sender", &header.sender)
        .name("via", &header.via)
        .name("timestamp", &header.timestamp)
        .name(
            "local_time",
            &time::shown_minute(&header.timestamp, offset_minutes),
        )
        .optional("field", hit.field.as_deref());
    match (&hit.snippet, snippet_state) {
        (_, Some(state)) => output.raw("snippet", "null").name("snippet_state", state),
        (Some(snippet), None) => output.text("snippet", snippet),
        (None, None) => output.raw("snippet", "null"),
    };
    output.finish()
}

fn facets_json(facets: &Facets) -> String {
    json::Object::new()
        .raw("source", &facet_json(&facets.source, FACET_LIMIT))
        .raw("session", &facet_json(&facets.session, FACET_LIMIT))
        .raw("kind", &facet_json(&facets.kind, FACET_LIMIT))
        .raw("sender", &facet_json(&facets.sender, FACET_LIMIT))
        .raw("date", &facet_json(&facets.date, FACET_LIMIT))
        .finish()
}

/// The most frequent values of a facet, most frequent first, at most `limit` of them.
fn facet_json(values: &BTreeMap<String, u64>, limit: usize) -> String {
    let mut entries = values.iter().collect::<Vec<_>>();
    entries.sort_by(|(left_value, left_count), (right_value, right_count)| {
        right_count
            .cmp(left_count)
            .then_with(|| left_value.cmp(right_value))
    });
    let items = entries.into_iter().take(limit).map(|(value, count)| {
        json::Object::new()
            .name("value", value)
            .number("count", *count)
            .finish()
    });
    json::Object::new()
        .number("distinct", values.len() as u64)
        .boolean("truncated", values.len() > limit)
        .raw("items", &json::array(items))
        .finish()
}

#[cfg(test)]
mod tests {
    use super::{
        history_map_json, run, scan_sequential, scan_timeline_run, search_page, Coverage,
        SearchHit, SearchRequest, SearchStats, TimelineBucket as SearchTimelineBucket,
        TimelineOrder, TimelinePage, TimelineRequest,
    };
    use crate::core::TimelineBucket;
    use crate::corpus::TimelineRun;
    use crate::format::{event_header_line, EventHeader};
    use std::fs::{self, File};
    use std::io::Write;

    #[test]
    fn timeline_defaults_to_recent_dates_first() {
        assert_eq!(TimelineOrder::default(), TimelineOrder::Desc);
    }

    fn coverage(raw: bool, output_bounded: u64, unreachable: u64, incomplete: u64) -> Coverage {
        Coverage {
            corpus_sources: 1,
            incomplete_sources: incomplete,
            output_bounded_sources: output_bounded,
            unreachable_sources: unreachable,
            unavailable_source_paths: 0,
            unreadable_records: 0,
            stale_sources: 0,
            unscanned_source_bytes: 0,
            synced_through_ms: Some(1_787_011_200_000),
            scanned_records: 1,
            raw,
            offset_minutes: 0,
        }
    }

    #[test]
    fn complete_source_scan_settles_absence() {
        assert!(coverage(false, 0, 0, 0)
            .absence_settled_through_ms()
            .is_none());
        assert!(coverage(false, 1, 0, 0)
            .absence_settled_through_ms()
            .is_none());
        assert_eq!(
            coverage(false, 0, 0, 0).empty_disposition(),
            "no_match_in_projection"
        );
        assert_eq!(
            coverage(false, 1, 0, 0).empty_disposition(),
            "no_match_in_projection"
        );
        assert_eq!(
            coverage(false, 1, 0, 0).disposition(),
            "projection_scanned_output_bounded"
        );
        assert_eq!(
            coverage(false, 0, 0, 1).disposition(),
            "projection_partially_scanned"
        );

        assert_eq!(
            coverage(true, 1, 0, 0).absence_settled_through_ms(),
            Some(1_787_011_200_000)
        );
        assert_eq!(
            coverage(true, 1, 0, 0).empty_disposition(),
            "no_match_in_source_records"
        );
        assert!(coverage(true, 0, 1, 0)
            .absence_settled_through_ms()
            .is_none());
        assert_eq!(
            coverage(true, 0, 1, 0).empty_disposition(),
            "no_match_partial_source_scan"
        );
        assert!(coverage(true, 0, 0, 1)
            .absence_settled_through_ms()
            .is_none());

        let mut stale = coverage(true, 0, 0, 0);
        stale.stale_sources = 1;
        stale.unscanned_source_bytes = 171;
        assert_eq!(
            stale.absence_settled_through_ms(),
            Some(1_787_011_200_000),
            "the boundary is still the boundary"
        );

        let mut stale_projection = coverage(false, 0, 0, 0);
        stale_projection.stale_sources = 1;
        assert_eq!(stale_projection.disposition(), "projection_behind_source");
    }

    #[test]
    fn raw_scan_finds_output_omitted_from_projection() {
        let root = std::env::temp_dir().join(format!("ebira-raw-scan-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("create temp directory");
        let source = root.join("session.jsonl");
        let output = root.join("corpus");

        let tail = "TAIL-ONLY-IN-SOURCE";
        let record = format!(
            "{{\"response_item\":{{\"type\":\"function_call_output\",\"call_id\":\"c1\",\"stdout\":\"HEAD {} {}\"}},\"session_id\":\"s\",\"turn_id\":\"t1\"}}\n",
            "filler ".repeat(200),
            tail
        );
        std::fs::write(&source, record.as_bytes()).expect("write source");
        let input = source.to_string_lossy().into_owned();
        crate::corpus::build(&[input], &output, false, 40, &[]).expect("build bounded corpus");

        let catalog = crate::corpus::source_catalog(&output).expect("catalog");
        let files = crate::corpus::corpus_files(&output).expect("corpus files");
        let request = |raw: bool| SearchRequest {
            query: tail.to_string(),
            limit: 10,
            raw,
            ..SearchRequest::default()
        };

        let projection = scan_sequential(&files, &catalog, &request(false)).expect("scan corpus");
        assert_eq!(
            projection.matched_events, 0,
            "the projection bounded this text away"
        );

        let source_scan = scan_sequential(&files, &catalog, &request(true)).expect("scan source");
        assert_eq!(source_scan.matched_events, 1, "the source still holds it");
        assert_eq!(source_scan.unreadable_records, 0);
        assert!(source_scan.unreachable_sources.is_empty());

        std::fs::remove_file(&source).expect("remove source");
        let lost = scan_sequential(&files, &catalog, &request(true)).expect("scan without source");
        assert_eq!(lost.matched_events, 0);
        assert_eq!(lost.unreachable_sources.len(), 1);
        assert!(lost.unreadable_records > 0);

        std::fs::remove_dir_all(&root).expect("remove temp directory");
    }

    #[test]
    fn zero_limit_is_rejected_before_scanning() {
        let result = run(
            std::path::Path::new("missing-corpus"),
            SearchRequest {
                query: "query".to_string(),
                limit: 0,
                ..SearchRequest::default()
            },
        );
        assert_eq!(
            result.expect_err("zero limit must fail").kind(),
            std::io::ErrorKind::InvalidInput
        );
    }

    #[test]
    fn search_page_orders_matches_by_timestamp() {
        let request = SearchRequest {
            limit: 2,
            ..SearchRequest::default()
        };
        let hit = |timestamp: &str, event_index: u64| SearchHit {
            instant: crate::time::instant(timestamp, 0),
            header: EventHeader {
                timestamp: timestamp.to_string(),
                event_index,
                source_id: "source".to_string(),
                ..EventHeader::default()
            },
            source_path: String::new(),
            field: None,
            snippet: None,
        };
        let page = search_page(
            vec![
                hit("2026-02-22T11:00:00Z", 2),
                hit("2026-02-22T09:00:00Z", 0),
                hit("2026-02-22T10:00:00Z", 1),
            ],
            &request,
        );
        assert_eq!(page.len(), 2);
        assert_eq!(page[0].header.event_index, 0);
        assert_eq!(page[1].header.event_index, 1);
    }

    #[test]
    fn history_map_returns_a_bounded_recent_date_page() {
        let mut stats = SearchStats::default();
        for date in ["2026-02-20", "2026-02-21", "2026-02-22"] {
            stats
                .timeline
                .insert(date.to_string(), SearchTimelineBucket::default());
        }
        let output = history_map_json(&stats, 0, 2);
        assert!(output.contains("\"returned_dates\":2"));
        assert!(output.contains("\"truncated\":true"));
        assert!(output.find("2026-02-22") < output.find("2026-02-21"));
        assert!(!output.contains("2026-02-20"));
        let next = history_map_json(&stats, 2, 2);
        assert!(next.contains("2026-02-20"));
    }

    #[test]
    fn timeline_date_run_applies_time_bounds() {
        let root =
            std::env::temp_dir().join(format!("ebira-timeline-time-filter-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).expect("create temp directory");
        let path = root.join("timeline.corpus");
        let mut file = File::create(&path).expect("create timeline corpus");
        for (event_index, timestamp) in [(0, "2026-02-22T10:00:00Z"), (1, "2026-02-22T11:00:00Z")] {
            let header = EventHeader {
                event_index,
                source_id: "source".to_string(),
                line: event_index + 1,
                session: "session".to_string(),
                turn: "turn".to_string(),
                kind: "user".to_string(),
                role: "user".to_string(),
                timestamp: timestamp.to_string(),
                body_len: 1,
                ..EventHeader::default()
            };
            file.write_all(event_header_line(&header).as_bytes())
                .expect("write header");
            file.write_all(b"x\n").expect("write body");
        }
        drop(file);
        let run = TimelineRun {
            source_id: "source".to_string(),
            date: "2026-02-22".to_string(),
            corpus_file: "timeline.corpus".to_string(),
            corpus_start: 0,
            corpus_end: fs::metadata(&path).expect("timeline metadata").len(),
            bucket: TimelineBucket::default(),
        };
        let request = TimelineRequest {
            date: Some("2026-02-22".to_string()),
            from: Some("2026-02-22T10:30:00Z".to_string()),
            range: crate::time::Range::parse(Some("2026-02-22T10:30:00Z"), None, 0)
                .expect("parse range"),
            limit: 10,
            ..TimelineRequest::default()
        };
        let mut page = TimelinePage::new(&request).expect("create timeline page");
        scan_timeline_run(&path, &run, "", &request, |hit| page.push(hit))
            .expect("scan timeline date run");
        assert_eq!(page.total, 1);
        assert_eq!(page.hits[0].header.timestamp, "2026-02-22T11:00:00Z");
        fs::remove_dir_all(&root).expect("remove temp directory");
    }
}
