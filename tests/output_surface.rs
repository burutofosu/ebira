use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const EBIRA: &str = env!("CARGO_BIN_EXE_ebira");

const PROSE_NAMES: &[&str] = &[
    "summary",
    "summary_ja",
    "guidance",
    "agent_guidance",
    "reason",
    "advice",
    "explanation",
    "hint",
    "note",
    "narrative",
    "interpretation",
];

/// Runs ebira with a home that holds no transcripts, so nothing outside the test is read.
fn ebira() -> Command {
    ebira_with_home(&std::env::temp_dir().join("ebira-test-empty-home"))
}

fn ebira_with_home(home: &Path) -> Command {
    let mut command = Command::new(EBIRA);
    command
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env_remove("CODEX_HOME")
        .env_remove("EBIRA_CORPUS");
    command
}

fn run(args: &[&str]) -> String {
    let output = ebira().args(args).output().expect("ebira runs");
    assert!(
        output.status.success(),
        "ebira {:?} failed: {}",
        args,
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).expect("ebira writes UTF-8")
}

fn run_failure(args: &[&str]) -> String {
    let output = ebira().args(args).output().expect("ebira runs");
    assert!(
        !output.status.success(),
        "ebira {:?} unexpectedly succeeded: {}",
        args,
        String::from_utf8_lossy(&output.stdout)
    );
    String::from_utf8(output.stdout).expect("ebira writes UTF-8")
}

fn run_with_default_corpus(args: &[&str], corpus: &str) -> String {
    let output = ebira()
        .args(args)
        .env("EBIRA_CORPUS", corpus)
        .output()
        .expect("ebira runs");
    assert!(
        output.status.success(),
        "ebira {:?} failed: {}",
        args,
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).expect("ebira writes UTF-8")
}

fn top_level_keys(json: &str) -> Vec<String> {
    let bytes = json.as_bytes();
    let mut keys = Vec::new();
    let mut depth = 0usize;
    let mut index = 0usize;
    while index < bytes.len() {
        match bytes[index] {
            b'"' => {
                let start = index + 1;
                let end = string_end(bytes, start);
                if depth == 1 && is_key(bytes, end) {
                    keys.push(json[start..end].to_string());
                }
                index = end + 1;
                continue;
            }
            b'{' | b'[' => depth += 1,
            b'}' | b']' => depth = depth.saturating_sub(1),
            _ => {}
        }
        index += 1;
    }
    keys
}

fn all_keys(json: &str) -> Vec<String> {
    let bytes = json.as_bytes();
    let mut keys = Vec::new();
    let mut index = 0usize;
    while index < bytes.len() {
        if bytes[index] == b'"' {
            let start = index + 1;
            let end = string_end(bytes, start);
            if is_key(bytes, end) {
                keys.push(json[start..end].to_string());
            }
            index = end + 1;
            continue;
        }
        index += 1;
    }
    keys
}

fn string_end(bytes: &[u8], start: usize) -> usize {
    let mut index = start;
    while index < bytes.len() {
        match bytes[index] {
            b'\\' => index += 2,
            b'"' => return index,
            _ => index += 1,
        }
    }
    bytes.len()
}

fn is_key(bytes: &[u8], end: usize) -> bool {
    let mut index = end + 1;
    while index < bytes.len() && bytes[index].is_ascii_whitespace() {
        index += 1;
    }
    bytes.get(index) == Some(&b':')
}

fn assert_surface(label: &str, json: &str, expected: &[&str]) {
    let mut found = top_level_keys(json);
    found.sort();
    found.dedup();
    let mut want = expected
        .iter()
        .map(|key| key.to_string())
        .collect::<Vec<_>>();
    want.sort();
    let added = found
        .iter()
        .filter(|key| !want.contains(key))
        .collect::<Vec<_>>();
    let removed = want
        .iter()
        .filter(|key| !found.contains(key))
        .collect::<Vec<_>>();
    assert!(
        added.is_empty(),
        "{label} emitted unexpected fields: {added:?}"
    );
    assert!(
        removed.is_empty(),
        "{label} no longer emits: {removed:?}. Readers depend on these."
    );
}

fn assert_no_prose(label: &str, json: &str) {
    let found = all_keys(json)
        .into_iter()
        .filter(|key| PROSE_NAMES.contains(&key.as_str()))
        .collect::<Vec<_>>();
    assert!(found.is_empty(), "{label} emitted prose fields: {found:?}");
}

struct Fixture {
    root: PathBuf,
}

impl Fixture {
    fn new(name: &str) -> Self {
        let root =
            std::env::temp_dir().join(format!("ebira-surface-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("create temp directory");
        std::fs::write(
            root.join("log.jsonl"),
            concat!(
                r#"{"type":"turn_started","session_id":"s1","turn_id":"t1","timestamp":"2026-08-16T00:00:00Z","cwd":"workspace"}"#, "\n",
                r#"{"event_msg":{"type":"user_message","message":"surface probe with --tool-output-chars 300"},"role":"user","session_id":"s1","turn_id":"t1"}"#, "\n",
                r#"{"response_item":{"type":"function_call","call_id":"c1","name":"echo","arguments":{"command":"echo hi"}},"turn_id":"t1"}"#, "\n",
                r#"{"response_item":{"type":"function_call_output","call_id":"c1","stdout":"hi"},"turn_id":"t1"}"#, "\n",
                r#"{"response_item":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"answered"}]},"turn_id":"t1"}"#, "\n",
            ),
        )
        .expect("write source");
        let source = root.join("log.jsonl");
        let corpus = root.join("corpus");
        run(&[
            "sync",
            "--source",
            source.to_str().expect("utf-8 path"),
            "--corpus",
            corpus.to_str().expect("utf-8 path"),
            "--tool-output-chars",
            "300",
        ]);
        Self { root }
    }

    fn corpus(&self) -> String {
        self.root
            .join("corpus")
            .to_str()
            .expect("utf-8 path")
            .to_string()
    }

    fn path(&self) -> &Path {
        &self.root
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(self.path());
    }
}

#[test]
fn command_output_matches_declared_schema() {
    let fixture = Fixture::new("keys");
    let corpus = fixture.corpus();

    let build = run(&["sync", "--corpus", &corpus]);
    assert_surface(
        "sync",
        &build,
        &[
            "disposition",
            "mode",
            "counter_scope",
            "sources_seen",
            "sources_processed",
            "sources_appended",
            "sources_reused",
            "records",
            "invalid_records",
            "partial_records",
            "timeline_runs",
            "corpus_bytes",
            "corpus_bytes_scope",
            "unreadable_source_paths",
            "changed_sources_total",
            "changed_sources_truncated",
            "changed_sources",
            "managed_imports",
            "unavailable_managed_imports",
            "detected_sources",
            "rebuild_cause",
            "corpus",
        ],
    );

    let status_keys = [
        "disposition",
        "mode",
        "corpus",
        "rules_version",
        "rules_current",
        "sources",
        "complete_sources",
        "incomplete_sources",
        "corpus_files",
        "partial_files",
        "corpus_bytes",
        "catalog_bytes",
        "timeline_present",
        "timeline_sources",
        "timeline_runs",
        "timeline_bytes",
        "registered_source_inputs",
        "managed_imports",
        "unavailable_managed_imports",
        "imports",
        "unavailable_source_paths",
        "source_availability_observed_at_ms",
        "source_availability_total",
        "source_availability_truncated",
        "source_availability",
        "source_availability_bytes",
    ];
    let status = run(&["status", "--corpus", &corpus]);
    assert_surface("status", &status, &status_keys);

    let resume = run(&["resume", "--corpus", &corpus]);
    assert_surface(
        "resume",
        &resume,
        &[
            "disposition",
            "mode",
            "source_id",
            "source_path",
            "source_disposition",
            "current_turn_state",
            "source_boundary_state",
            "observed_boundary",
            "source_freshness",
            "unscanned_source_bytes",
            "next_recall",
            "checkpoint_valid",
            "session_id",
            "latest_turn_id",
            "matched_events",
            "current",
            "latest_human_message",
            "compactions",
            "latest_event",
            "previous_turn",
            "next_cursor",
        ],
    );

    let source = fixture
        .path()
        .join("log.jsonl")
        .to_str()
        .expect("utf-8 path")
        .to_string();
    let imported = run(&[
        "import",
        "--source",
        &source,
        "--provenance",
        "surface-test",
        "--label",
        "surface",
        "--corpus",
        &corpus,
    ]);
    assert_surface(
        "import",
        &imported,
        &[
            "disposition",
            "mode",
            "import_id",
            "provenance",
            "label",
            "source_computer",
            "original_path",
            "imported_at_ms",
            "store",
            "registry",
            "managed_source",
            "file_manifest",
            "files_copied",
            "bytes_copied",
            "copy_disposition",
            "projection_state",
            "next_actions",
        ],
    );
    let with_import = run(&["status", "--corpus", &corpus]);
    assert_surface("status with an import", &with_import, &status_keys);
    assert!(
        with_import.contains("\"managed_imports\":1")
            && with_import.contains("\"imports\":[{\"import_id\"")
            && with_import.contains("\"label\":\"surface\""),
        "status lists the registered import: {with_import}"
    );
}

#[test]
fn removed_source_is_reported_as_unavailable() {
    let root = std::env::temp_dir().join(format!(
        "ebira-surface-missing-after-sync-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("create temp directory");
    let present = root.join("present.jsonl");
    let missing = root.join("missing.jsonl");
    let record = concat!(
        r#"{"event_msg":{"type":"user_message","message":"availability probe"},"role":"user","session_id":"s","turn_id":"t"}"#,
        "\n"
    );
    std::fs::write(&present, record).expect("write present source");
    std::fs::write(&missing, record).expect("write source that will disappear");
    let corpus = root.join("corpus");
    run(&[
        "sync",
        "--source",
        present.to_str().expect("utf-8 path"),
        "--source",
        missing.to_str().expect("utf-8 path"),
        "--corpus",
        corpus.to_str().expect("utf-8 path"),
    ]);
    std::fs::remove_file(&missing).expect("remove registered source");

    let sync = run(&["sync", "--corpus", corpus.to_str().expect("utf-8 path")]);
    assert!(
        sync.contains("\"unreadable_source_paths\":1"),
        "the sync reports the path it could not reach: {sync}"
    );
    let status = run(&["status", "--corpus", corpus.to_str().expect("utf-8 path")]);
    assert!(
        status.contains("\"disposition\":\"source_paths_unavailable\"")
            && status.contains("\"unavailable_source_paths\":1")
            && status.contains("\"disposition\":\"missing\""),
        "later status keeps the placement fact without keeping stale content: {status}"
    );
    let raw = run(&[
        "search",
        "--corpus",
        corpus.to_str().expect("utf-8 path"),
        "--query",
        "not-in-either-source",
        "--raw",
    ]);
    assert!(
        raw.contains("\"unavailable_source_paths\":1")
            && raw.contains("\"absence_settled_through\":null"),
        "raw search settled absence with an unavailable source: {raw}"
    );
    std::fs::remove_dir_all(root).expect("remove temp directory");
}

#[test]
fn non_corpus_directory_returns_an_error() {
    let root =
        std::env::temp_dir().join(format!("ebira-surface-not-a-corpus-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("create ordinary directory");
    let result = run_failure(&["status", "--corpus", root.to_str().expect("utf-8 path")]);
    assert!(
        result.contains("\"disposition\":\"error\"")
            && result.contains("no current corpus catalog"),
        "non-corpus directory was accepted: {result}"
    );
    std::fs::remove_dir_all(root).expect("remove temp directory");
}

#[test]
fn commits_rejects_a_corrupt_segment() {
    let fixture = Fixture::new("corrupt-commits-segment");
    let corpus = fixture.corpus();
    let repo = fixture.path().join("repo");
    std::fs::create_dir_all(&repo).expect("create temporary repository");
    let git = Command::new("git")
        .arg("init")
        .arg("--quiet")
        .current_dir(&repo)
        .status()
        .expect("git init runs");
    assert!(git.success(), "git init failed");
    let segment = std::fs::read_dir(fixture.path().join("corpus").join("segments"))
        .expect("read corpus segments")
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .find(|path| path.extension().and_then(|value| value.to_str()) == Some("corpus"))
        .expect("corpus segment");
    std::fs::write(&segment, b"not-an-ebira-event-header\n").expect("corrupt disposable segment");

    let result = run_failure(&[
        "commits",
        "--corpus",
        &corpus,
        "--repo",
        repo.to_str().expect("utf-8 path"),
    ]);
    assert!(
        result.contains("\"disposition\":\"error\"")
            && result.contains("rebuild it with `ebira sync --rebuild`"),
        "commits accepted a corrupt segment: {result}"
    );
}

#[test]
fn sync_and_timeline_report_value_scopes() {
    let fixture = Fixture::new("self-reporting-scopes");
    let corpus = fixture.corpus();
    let sync = run(&["sync", "--corpus", &corpus]);
    assert!(
        sync.contains("\"counter_scope\":\"this_command\"")
            && sync.contains("\"corpus_bytes_scope\":\"current_projection\""),
        "sync counters name the command whose work they count: {sync}"
    );
    let timeline = run(&["timeline", "--corpus", &corpus, "--limit", "5"]);
    assert!(
        timeline.contains("\"snippet\":null,\"snippet_state\":\"not_loaded_in_map\""),
        "timeline did not identify an unloaded snippet: {timeline}"
    );
}

#[test]
fn resume_candidates_report_order_and_coverage() {
    let root = std::env::temp_dir().join(format!(
        "ebira-surface-resume-candidates-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("create temp directory");
    let older = root.join("older.jsonl");
    let newer = root.join("newer.jsonl");
    std::fs::write(
        &older,
        concat!(
            r#"{"event_msg":{"type":"user_message","message":"older"},"role":"user","session_id":"old","turn_id":"t","timestamp":"2026-08-20T00:00:00Z"}"#,
            "\n"
        ),
    )
    .expect("write older source");
    std::fs::write(
        &newer,
        concat!(
            r#"{"event_msg":{"type":"user_message","message":"newer"},"role":"user","session_id":"new","turn_id":"t","timestamp":"2026-08-21T00:00:00Z"}"#,
            "\n"
        ),
    )
    .expect("write newer source");
    let corpus = root.join("corpus");
    run(&[
        "sync",
        "--source",
        older.to_str().expect("utf-8 path"),
        "--source",
        newer.to_str().expect("utf-8 path"),
        "--corpus",
        corpus.to_str().expect("utf-8 path"),
    ]);
    let candidates = run(&["resume", "--corpus", corpus.to_str().expect("utf-8 path")]);
    assert_surface(
        "ambiguous resume",
        &candidates,
        &[
            "disposition",
            "mode",
            "requested_session",
            "candidate_order",
            "candidate_count",
            "candidates_returned",
            "candidates_truncated",
            "candidates",
        ],
    );
    let newer_position = candidates.find("newer.jsonl").expect("newer candidate");
    let older_position = candidates.find("older.jsonl").expect("older candidate");
    assert!(
        candidates.contains("\"candidate_order\":\"last_event_at_desc_then_modified_ms_desc\"")
            && candidates.contains("\"candidates_returned\":2")
            && candidates.contains("\"candidates_truncated\":false")
            && candidates.contains("\"last_event_at\":\"2026-08-21T00:00:00Z\"")
            && newer_position < older_position,
        "the latest observed event chooses the first candidate in one read: {candidates}"
    );
    std::fs::remove_dir_all(root).expect("remove temp directory");
}

#[test]
fn cli_uses_default_corpus_and_lists_valid_options() {
    let fixture = Fixture::new("default-corpus-and-help");
    let corpus = fixture.corpus();
    let status = run_with_default_corpus(&["status"], &corpus);
    assert!(
        status.contains("\"mode\":\"compact_literal_corpus\"")
            && status.contains(&format!("\"corpus\":{}", json_literal(&corpus))),
        "status resolves EBIRA_CORPUS when --corpus is omitted: {status}"
    );
    let sync = run_with_default_corpus(&["sync"], &corpus);
    assert!(
        sync.contains("\"counter_scope\":\"this_command\""),
        "sync resolves the same default when --corpus is omitted: {sync}"
    );

    let resume_help = run(&["resume", "--help"]);
    assert!(
        resume_help.contains("ebira resume")
            && !resume_help.contains("--limit")
            && !resume_help.contains("--raw")
            && !resume_help.contains("--ignore-case"),
        "resume help lists only options resume accepts: {resume_help}"
    );
    let search_help = run(&["search", "--help"]);
    assert!(
        search_help.contains("--limit")
            && search_help.contains("--raw")
            && search_help.contains("--ignore-case"),
        "search help retains its valid shared options: {search_help}"
    );
    assert_eq!(
        run(&["help", "search"]),
        search_help,
        "`ebira help <command>` and `<command> --help` agree"
    );
    let version = run(&["--version"]);
    assert_eq!(
        version.trim(),
        format!("ebira {}", env!("CARGO_PKG_VERSION"))
    );
    let overview = run(&[]);
    assert_eq!(overview, run(&["help"]));
    let commands: Vec<_> = overview
        .lines()
        .filter_map(|line| line.strip_prefix("  "))
        .filter_map(|line| line.split_whitespace().next())
        .collect();
    assert_eq!(
        commands,
        [
            "sync", "status", "sessions", "said", "resume", "search", "history", "timeline",
            "context", "follow", "commits", "import",
        ]
    );
    let unknown = run_failure(&["corpus", "--source", "x"]);
    assert!(
        unknown.contains("unknown command: corpus; run `ebira help`"),
        "{unknown}"
    );
    let wrong_option = run_failure(&["search", "--query", "x", "--output", "y"]);
    assert!(
        wrong_option.contains("unknown option for search: --output; run `ebira help search`"),
        "{wrong_option}"
    );
}

fn json_literal(value: &str) -> String {
    let mut output = String::from("\"");
    for character in value.chars() {
        match character {
            '\\' => output.push_str("\\\\"),
            '"' => output.push_str("\\\""),
            character => output.push(character),
        }
    }
    output.push('"');
    output
}

#[test]
fn results_exclude_generated_prose() {
    let fixture = Fixture::new("prose");
    let corpus = fixture.corpus();

    assert_no_prose("status", &run(&["status", "--corpus", &corpus]));
    assert_no_prose("resume", &run(&["resume", "--corpus", &corpus]));
    assert_no_prose(
        "timeline",
        &run(&["timeline", "--corpus", &corpus, "--limit", "5"]),
    );
    assert_no_prose(
        "history",
        &run(&["history", "--corpus", &corpus, "--query", "probe"]),
    );
    assert_no_prose(
        "search",
        &run(&["search", "--corpus", &corpus, "--query", "probe"]),
    );
    assert_no_prose(
        "search (no match)",
        &run(&["search", "--corpus", &corpus, "--query", "absent-zzz"]),
    );
    assert_no_prose(
        "history (no match)",
        &run(&["history", "--corpus", &corpus, "--query", "absent-zzz"]),
    );
    let source = fixture
        .path()
        .join("log.jsonl")
        .to_str()
        .expect("utf-8 path")
        .to_string();
    assert_no_prose(
        "import",
        &run(&[
            "import",
            "--source",
            &source,
            "--provenance",
            "surface-test",
            "--label",
            "surface",
            "--corpus",
            &corpus,
        ]),
    );
    assert_no_prose(
        "status with an import",
        &run(&["status", "--corpus", &corpus]),
    );
}

#[test]
fn option_like_literal_is_searchable() {
    let fixture = Fixture::new("attached");
    let corpus = fixture.corpus();
    let found = run(&["search", "--corpus", &corpus, "--query=--tool-output-chars"]);
    assert!(
        found.contains("\"query\":\"--tool-output-chars\"") && found.contains("surface probe"),
        "the query is the literal, not the option: {found}"
    );
    let plain = run(&["search", "--corpus", &corpus, "--query", "probe"]);
    assert!(plain.contains("\"query\":\"probe\""), "{plain}");
}

#[test]
fn next_action_contains_only_request_fields() {
    let fixture = Fixture::new("actions");
    let corpus = fixture.corpus();
    let miss = run(&["search", "--corpus", &corpus, "--query", "absent-zzz"]);
    assert!(
        miss.contains("\"action\":\"search\"") && miss.contains("\"raw\":true"),
        "a projection miss routes to the source: {miss}"
    );
    for key in ["\"reason\"", "\"advice\"", "\"guidance\""] {
        assert!(
            !miss.contains(key),
            "next action contains a forbidden field {key}: {miss}"
        );
    }
}

fn run_with_closed_stdout(args: &[&str]) -> std::process::Output {
    let (reader, writer) = std::io::pipe().expect("create pipe");
    drop(reader);
    ebira()
        .args(args)
        .stdout(writer)
        .output()
        .expect("ebira runs with an already closed reader")
}

#[test]
fn commands_exit_cleanly_when_the_output_reader_closes() {
    let fixture = Fixture::new("closed-stdout");
    let corpus = fixture.corpus();
    let source = fixture.path().join("log.jsonl");
    let found = run(&["search", "--corpus", &corpus, "--query", "probe"]);
    let source_id = found
        .split("\"source_id\":\"")
        .nth(1)
        .unwrap()
        .split('"')
        .next()
        .unwrap();
    let repo = fixture.path().join("git-repo");
    let initialized = Command::new("git")
        .args(["init", "--quiet"])
        .arg(&repo)
        .output()
        .expect("git init runs");
    assert!(initialized.status.success());
    let commands = [
        vec!["said", "--corpus", &corpus, "--format", "text"],
        vec!["said", "--corpus", &corpus],
        vec![],
        vec!["help"],
        vec!["help", "search"],
        vec!["search", "--help"],
        vec!["--version"],
        vec!["search", "--corpus", &corpus, "--query", "probe"],
        vec!["history", "--corpus", &corpus, "--query", "probe"],
        vec!["timeline", "--corpus", &corpus],
        vec!["timeline", "--corpus", &corpus, "--date", "2026-08-16"],
        vec!["resume", "--corpus", &corpus, "--session", "s1"],
        vec!["resume", "--corpus", &corpus, "--brief"],
        vec!["resume", "--corpus", &corpus, "--session", "missing"],
        vec!["resume", "--corpus", &corpus, "--source-id", "missing"],
        vec!["status", "--corpus", &corpus],
        vec![
            "context",
            "--corpus",
            &corpus,
            "--source-id",
            source_id,
            "--byte-start",
            "0",
            "--byte-len",
            "1",
        ],
        vec![
            "follow",
            "--corpus",
            &corpus,
            "--source",
            source.to_str().unwrap(),
            "--after-byte",
            "0",
            "--seconds",
            "0",
        ],
        vec![
            "follow",
            "--corpus",
            &corpus,
            "--source",
            source.to_str().unwrap(),
            "--seconds",
            "0",
        ],
        vec![
            "commits",
            "--corpus",
            &corpus,
            "--repo",
            repo.to_str().unwrap(),
        ],
        vec![
            "import",
            "--corpus",
            &corpus,
            "--source",
            source.to_str().unwrap(),
            "--provenance",
            "test",
            "--label",
            "pipe",
        ],
        vec!["sync", "--corpus", &corpus],
        vec!["timeline", "--corpus", &corpus, "--rebuild"],
    ];
    for args in commands {
        let output = run_with_closed_stdout(&args);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success(),
            "{args:?}: {:?}: {stderr}",
            output.status.code()
        );
        assert!(
            !stderr.contains("panicked")
                && !stderr.contains("Broken pipe")
                && !stderr.contains("failed printing"),
            "{args:?}: {stderr}"
        );
    }
}

#[test]
fn a_closed_stdout_does_not_hide_command_errors() {
    let output = run_with_closed_stdout(&["unknown-command"]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{stderr}");
    assert!(
        stderr.contains("unknown command: unknown-command"),
        "{stderr}"
    );
    assert!(!stderr.contains("panicked"), "{stderr}");
}

#[test]
fn closed_stderr_cannot_panic_during_progress_or_error_reporting() {
    let fixture = Fixture::new("closed-stderr");
    let corpus = fixture.corpus();
    for (args, code) in [
        (vec!["sync", "--corpus", &corpus], 0),
        (vec!["timeline", "--corpus", &corpus, "--rebuild"], 0),
        (vec!["unknown-command"], 1),
    ] {
        let (reader, writer) = std::io::pipe().expect("create pipe");
        drop(reader);
        let output = ebira()
            .args(&args)
            .stderr(writer)
            .output()
            .expect("ebira runs");
        assert_eq!(output.status.code(), Some(code), "{args:?}");
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(stdout.contains("\"disposition\":"), "{args:?}: {stdout}");
    }
}

#[cfg(target_os = "linux")]
#[test]
fn other_stdout_errors_remain_failures() {
    let full = std::fs::OpenOptions::new()
        .write(true)
        .open("/dev/full")
        .unwrap();
    let output = ebira().arg("help").stdout(full).output().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains("ebira:"), "{stderr}");
    assert!(!stderr.contains("panicked"), "{stderr}");
}

#[test]
fn first_sync_reads_the_default_transcript_directories() {
    let root = std::env::temp_dir().join(format!(
        "ebira-surface-default-sources-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    let home = root.join("home");
    let archived = home.join(".codex").join("archived_sessions");
    let codex = home
        .join(".codex")
        .join("sessions")
        .join("2026")
        .join("08")
        .join("16");
    std::fs::create_dir_all(&archived).expect("create archived session directory");
    std::fs::create_dir_all(&codex).expect("create Codex session directory");
    std::fs::write(
        archived.join("rollout-2026-08-16T00-00-00-archived.jsonl"),
        concat!(
            r#"{"timestamp":"2026-08-16T00:00:00Z","type":"event_msg","payload":{"type":"user_message","message":"archived session marker"}}"#,
            "\n"
        ),
    )
    .expect("write archived rollout");
    std::fs::write(
        codex.join("rollout-2026-08-16T00-00-00-s-codex.jsonl"),
        concat!(
            r#"{"timestamp":"2026-08-16T00:00:01Z","type":"session_meta","payload":{"id":"s-codex","cwd":"/work"}}"#,
            "\n",
            r#"{"timestamp":"2026-08-16T00:00:02Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"default codex marker"}]}}"#,
            "\n"
        ),
    )
    .expect("write Codex rollout");
    let corpus = root.join("corpus");
    let corpus = corpus.to_str().expect("utf-8 path");
    let run_home = |args: &[&str]| {
        let output = ebira_with_home(&home)
            .args(args)
            .output()
            .expect("ebira runs");
        assert!(
            output.status.success(),
            "ebira {:?} failed: {}",
            args,
            String::from_utf8_lossy(&output.stdout)
        );
        String::from_utf8(output.stdout).expect("ebira writes UTF-8")
    };

    let first = run_home(&["sync", "--corpus", corpus]);
    assert!(
        first.contains("\"sources_seen\":2")
            && first.contains("archived_sessions")
            && first.contains(".codex")
            && !first.contains("\"detected_sources\":[]"),
        "the first sync finds both active and archived sessions: {first}"
    );
    let again = run_home(&["sync", "--corpus", corpus]);
    assert!(
        again.contains("\"detected_sources\":[]") && again.contains("\"sources_seen\":2"),
        "later syncs use the registered sources: {again}"
    );
    let said = run_home(&["said", "--corpus", corpus]);
    assert!(
        said.contains("archived session marker")
            && said.contains("default codex marker")
            && said.contains("\"total_messages\":2"),
        "both transcripts were read as the person's messages: {said}"
    );
    std::fs::remove_dir_all(root).expect("remove temp directory");
}

#[test]
fn copied_transcripts_are_recognised_by_their_records() {
    let root = std::env::temp_dir().join(format!(
        "ebira-surface-copied-transcripts-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    let copies = root.join("copies-from-another-computer");
    std::fs::create_dir_all(&copies).expect("create copy directory");
    std::fs::write(
        copies.join("copy.jsonl"),
        concat!(
            r#"{"type":"response_item","timestamp":"2026-08-16T00:00:00Z","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"<environment_context>injected</environment_context>"}]}}"#,
            "\n",
            r#"{"type":"event_msg","timestamp":"2026-08-16T00:00:01Z","payload":{"type":"user_message","message":"copied codex words"}}"#,
            "\n"
        ),
    )
    .expect("write copied rollout");
    std::fs::write(
        copies.join("unknown.jsonl"),
        concat!(
            r#"{"type":"user","message":{"role":"user","content":"unattributed words"},"sessionId":"s","uuid":"u"}"#,
            "\n"
        ),
    )
    .expect("write a log with no Codex metadata");
    let corpus = root.join("corpus");
    let corpus = corpus.to_str().expect("utf-8 path");
    run(&[
        "sync",
        "--source",
        copies.to_str().expect("utf-8 path"),
        "--corpus",
        corpus,
    ]);
    let said = run(&["said", "--corpus", corpus]);
    assert!(
        said.contains("copied codex words")
            && !said.contains("unattributed words")
            && !said.contains("environment_context")
            && said.contains("\"source_id\":\"codex-"),
        "a rollout outside .codex is still read as Codex: {said}"
    );
    let unknown = run(&[
        "search",
        "--corpus",
        corpus,
        "--query",
        "unattributed words",
    ]);
    assert!(
        unknown.contains("\"source_id\":\"other-") && unknown.contains("\"sender\":\"unknown\""),
        "unrecognised JSONL stays searchable without assuming who wrote its messages: {unknown}"
    );
    let other = run(&["sessions", "--corpus", corpus, "--all", "--app", "other"]);
    assert!(
        other.contains("\"total_sessions\":1")
            && other.contains("\"person_messages\":0")
            && other.contains("\"sources\":[\"other-"),
        "only the unidentified log belongs to the other group: {other}"
    );
    std::fs::remove_dir_all(root).expect("remove temp directory");
}

fn mark_other_as_retired(corpus: &str) {
    // Simulate an older catalog, including an outstanding request in a retired format.
    let path = Path::new(corpus).join("sources.tsv");
    let catalog = std::fs::read_to_string(&path).unwrap();
    let mut old = String::new();
    for line in catalog.lines() {
        if line.starts_with("other-") {
            let mut columns: Vec<_> = line.split('\t').collect();
            columns[1] = "retired";
            columns[20] = "retired%09call%09key";
            old.push_str(&columns.join("\t"));
        } else {
            old.push_str(line);
        }
        old.push('\n');
    }
    std::fs::write(&path, old).unwrap();
    rewrite_catalog_header(corpus, |header| {
        format!("{}\trules=0", header.split("\trules=").next().unwrap())
    });
}

#[test]
fn upgrades_do_not_switch_a_private_corpus_to_the_default_directories() {
    let fixture = Fixture::new("retired-only");
    let corpus = fixture.corpus();
    let defaults = fixture.root.join(".codex/sessions");
    std::fs::create_dir_all(&defaults).unwrap();
    std::fs::copy(
        "examples/codex-session.jsonl",
        defaults.join("unrelated.jsonl"),
    )
    .unwrap();
    let catalog = Path::new(&corpus).join("sources.tsv");
    mark_other_as_retired(&corpus);
    assert!(run(&["status", "--corpus", &corpus]).contains("\"rules_current\":false"));
    for command in ["said", "sessions", "search", "resume", "timeline"] {
        assert!(run_failure(&[command, "--corpus", &corpus]).contains("ebira sync"));
    }
    for format in [9, 8, 7] {
        if format < 9 {
            let old = std::fs::read_to_string(&catalog)
                .unwrap()
                .lines()
                .map(|line| {
                    line.replace(&format!("v={}", format + 1), &format!("v={format}"))
                        .split('\t')
                        .take(if format == 8 { 21 } else { 20 })
                        .collect::<Vec<_>>()
                        .join("\t")
                })
                .collect::<Vec<_>>()
                .join("\n");
            std::fs::write(&catalog, old + "\n").unwrap();
        }
        let before = std::fs::read(&catalog).unwrap();
        let output = ebira_with_home(&fixture.root)
            .args(["sync", "--corpus", &corpus])
            .output()
            .unwrap();
        assert!(
            !output.status.success(),
            "format {format} imported unrelated logs"
        );
        assert!(String::from_utf8_lossy(&output.stderr).contains("--source"));
        assert_eq!(std::fs::read(&catalog).unwrap(), before);
    }
    let chosen = run(&[
        "sync",
        "--corpus",
        &corpus,
        "--source",
        "examples/codex-session.jsonl",
    ]);
    assert!(chosen.contains("\"sources_seen\":1"), "{chosen}");
    assert!(run(&["said", "--corpus", &corpus]).contains("4xx"));
    assert!(fixture.root.join("log.jsonl").is_file());
}

#[test]
fn sync_drops_roots_exclusive_to_retired_apps_without_touching_their_logs() {
    let root = std::env::temp_dir().join(format!("ebira-upgrade-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let retired = root.join("old-logs");
    let copy = retired.join("copy.jsonl");
    std::fs::create_dir_all(&retired).unwrap();
    let contents = "{\"type\":\"note\",\"text\":\"private note\"}\n";
    std::fs::write(&copy, contents).unwrap();
    let dir = root.join("corpus");
    let corpus = dir.to_str().unwrap();
    let other = retired.to_str().unwrap();
    run(&[
        "sync",
        "--corpus",
        corpus,
        "--source",
        other,
        "--source",
        "examples/codex-session.jsonl",
    ]);
    mark_other_as_retired(corpus);

    // Interrupt the upgrade between writing the segments and committing the catalog.
    let timeline = dir.join("timeline.tsv");
    std::fs::remove_file(&timeline).unwrap();
    std::fs::create_dir(&timeline).unwrap();
    run_failure(&["sync", "--corpus", corpus]);
    std::fs::remove_dir(&timeline).unwrap();
    assert!(run_failure(&["said", "--corpus", corpus]).contains("ebira sync"));
    let synced = run(&["sync", "--corpus", corpus]);
    assert!(synced.contains("\"sources_seen\":1"), "{synced}");
    assert!(run(&["said", "--corpus", corpus]).contains("4xx"));
    assert!(!std::fs::read_to_string(dir.join("source-inputs.tsv"))
        .unwrap()
        .contains("old-logs"));
    assert_eq!(std::fs::read_to_string(&copy).unwrap(), contents);
    let explicit = run(&["sync", "--corpus", corpus, "--source", other]);
    assert!(explicit.contains("\"sources_seen\":2"), "{explicit}");
    for command in ["sessions", "said"] {
        let failure = ebira()
            .args([command, "--corpus", corpus, "--app", "retired"])
            .output()
            .unwrap();
        assert!(!failure.status.success());
        assert!(String::from_utf8_lossy(&failure.stderr).contains("--app must be codex|other"));
    }
    std::fs::remove_dir_all(root).unwrap();
}

fn rewrite_catalog_header(corpus: &str, edit: impl Fn(&str) -> String) {
    let catalog = Path::new(corpus).join("sources.tsv");
    let text = std::fs::read_to_string(&catalog).expect("read catalog");
    let (header, rest) = text.split_once('\n').expect("catalog header");
    std::fs::write(&catalog, format!("{}\n{}", edit(header), rest)).expect("write catalog");
}

#[test]
fn sync_rebuilds_a_corpus_made_under_other_reading_rules() {
    let fixture = Fixture::new("rules-version");
    let corpus = fixture.corpus();
    let current = run(&["status", "--corpus", &corpus]);
    assert!(current.contains("\"rules_current\":true"), "{current}");

    // A catalog written before the reading rules were versioned declares none.
    rewrite_catalog_header(&corpus, |header| {
        header
            .split('\t')
            .filter(|part| !part.starts_with("rules="))
            .collect::<Vec<_>>()
            .join("\t")
    });
    let stale = run(&["status", "--corpus", &corpus]);
    assert!(
        stale.contains("\"rules_version\":0,\"rules_current\":false"),
        "{stale}"
    );
    let rebuilt = run(&["sync", "--corpus", &corpus]);
    assert!(
        rebuilt.contains("\"rebuild_cause\":\"rules_changed\"")
            && rebuilt.contains("\"sources_processed\":1")
            && rebuilt.contains("\"sources_reused\":0"),
        "a corpus made under other rules is rebuilt from the logs: {rebuilt}"
    );
    let again = run(&["sync", "--corpus", &corpus]);
    assert!(
        again.contains("\"rebuild_cause\":null") && again.contains("\"sources_reused\":1"),
        "a current corpus is synced incrementally: {again}"
    );
    let requested = run(&["sync", "--corpus", &corpus, "--rebuild"]);
    assert!(
        requested.contains("\"rebuild_cause\":\"requested\"")
            && requested.contains("\"sources_processed\":1"),
        "{requested}"
    );
}

#[test]
fn sync_rebuilds_a_corpus_written_in_another_format() {
    let fixture = Fixture::new("format-version");
    let corpus = fixture.corpus();
    let path = Path::new(&corpus).join("sources.tsv");
    let old = std::fs::read_to_string(&path)
        .unwrap()
        .lines()
        .map(|line| {
            line.replace("v=9", "v=8")
                .split('\t')
                .take(21)
                .collect::<Vec<_>>()
                .join("\t")
        })
        .collect::<Vec<_>>()
        .join("\n");
    std::fs::write(path, old + "\n").unwrap();
    // Unregistered files under the former storage layout must be preserved.
    let legacy = Path::new(&corpus).join("corpus");
    std::fs::create_dir_all(&legacy).expect("create legacy segment directory");
    std::fs::write(
        legacy.join("codex-0000000000000000.corpus"),
        "old segment\n",
    )
    .expect("write legacy segment");
    let refused = run_failure(&["search", "--corpus", &corpus, "--query", "probe"]);
    assert!(
        refused.contains("run `ebira sync`, which rebuilds it"),
        "{refused}"
    );
    let rebuilt = run(&["sync", "--corpus", &corpus]);
    assert!(
        rebuilt.contains("\"rebuild_cause\":\"format_changed\""),
        "{rebuilt}"
    );
    assert_eq!(
        std::fs::read_to_string(legacy.join("codex-0000000000000000.corpus")).unwrap(),
        "old segment\n"
    );
    let found = run(&["search", "--corpus", &corpus, "--query", "surface probe"]);
    assert!(found.contains("\"total_candidates\":1"), "{found}");
}

#[test]
fn concurrent_syncs_and_reads_leave_one_consistent_corpus() {
    let fixture = Fixture::new("concurrent");
    let corpus = fixture.corpus();
    let logs = fixture.path().join("more");
    std::fs::create_dir_all(&logs).expect("create log directory");
    let record = |index: usize, turn: &str| {
        format!(
            "{{\"event_msg\":{{\"type\":\"user_message\",\"message\":\"concurrent marker {index} {turn}\"}},\"role\":\"user\",\"session_id\":\"s{index}\",\"turn_id\":\"{turn}\"}}\n"
        )
    };
    for index in 0..40 {
        std::fs::write(logs.join(format!("log-{index}.jsonl")), record(index, "t1"))
            .expect("write source");
    }
    run(&[
        "sync",
        "--corpus",
        &corpus,
        "--source",
        logs.to_str().expect("utf-8 path"),
    ]);
    for index in 0..40 {
        let path = logs.join(format!("log-{index}.jsonl"));
        let mut text = std::fs::read_to_string(&path).expect("read source");
        text.push_str(&record(index, "t2"));
        std::fs::write(&path, text).expect("append to source");
    }

    let children = (0..8)
        .map(|index| {
            let args: Vec<&str> = if index % 2 == 0 {
                vec!["sync", "--corpus", &corpus]
            } else {
                vec![
                    "search",
                    "--corpus",
                    &corpus,
                    "--query",
                    "concurrent marker",
                ]
            };
            ebira()
                .args(&args)
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .expect("start ebira")
        })
        .collect::<Vec<_>>();
    for child in children {
        let output = child.wait_with_output().expect("ebira finishes");
        assert!(
            output.status.success(),
            "a command run beside others failed: {}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let status = run(&["status", "--corpus", &corpus]);
    assert!(
        status.contains("\"incomplete_sources\":0") && status.contains("\"partial_files\":0"),
        "{status}"
    );
    let found = run(&[
        "search",
        "--corpus",
        &corpus,
        "--query",
        "concurrent marker",
        "--limit",
        "200",
    ]);
    assert!(found.contains("\"total_candidates\":80"), "{found}");
}

/// A directory that cannot be listed this time is reported, and what was read from it before
/// stays searchable; only a source that is gone loses its projection.
#[cfg(unix)]
#[test]
fn an_unreadable_directory_keeps_its_projection() {
    use std::os::unix::fs::PermissionsExt;
    let root =
        std::env::temp_dir().join(format!("ebira-surface-unreadable-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let logs = root.join("logs");
    for name in ["open", "closed"] {
        std::fs::create_dir_all(logs.join(name)).expect("create log directory");
        std::fs::write(
            logs.join(name).join(format!("{name}.jsonl")),
            format!(
                "{{\"event_msg\":{{\"type\":\"user_message\",\"message\":\"{name} marker\"}},\"role\":\"user\",\"session_id\":\"{name}\",\"turn_id\":\"t\"}}\n"
            ),
        )
        .expect("write source");
    }
    let corpus = root.join("corpus");
    let corpus = corpus.to_str().expect("utf-8 path");
    run(&[
        "sync",
        "--source",
        logs.to_str().expect("utf-8 path"),
        "--corpus",
        corpus,
    ]);
    let closed = logs.join("closed");
    std::fs::set_permissions(&closed, std::fs::Permissions::from_mode(0o000))
        .expect("close the directory");
    if std::fs::read_dir(&closed).is_ok() {
        // Running with privileges that ignore permissions; nothing to observe.
        std::fs::set_permissions(&closed, std::fs::Permissions::from_mode(0o755))
            .expect("open the directory");
        std::fs::remove_dir_all(&root).expect("remove temp directory");
        return;
    }
    let sync = run(&["sync", "--corpus", corpus]);
    std::fs::set_permissions(&closed, std::fs::Permissions::from_mode(0o755))
        .expect("open the directory");
    assert!(sync.contains("\"unreadable_source_paths\":1"), "{sync}");
    let found = run(&["search", "--corpus", corpus, "--query", "closed marker"]);
    assert!(
        found.contains("\"total_candidates\":1"),
        "the projection of an unreadable directory is kept: {found}"
    );
    std::fs::remove_dir_all(&root).expect("remove temp directory");
}

#[test]
fn a_shortened_tool_output_is_marked_in_the_event_header() {
    let root =
        std::env::temp_dir().join(format!("ebira-surface-cut-header-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("create temp directory");
    let source = root.join("log.jsonl");
    std::fs::write(
        &source,
        concat!(
            r#"{"response_item":{"type":"function_call_output","call_id":"c1","output":"0123456789 well past the limit"},"turn_id":"t1"}"#,
            "\n",
            r#"{"response_item":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"short"}]},"turn_id":"t1"}"#,
            "\n",
        ),
    )
    .expect("write source");
    let corpus = root.join("corpus");
    run(&[
        "sync",
        "--source",
        source.to_str().expect("utf-8 path"),
        "--corpus",
        corpus.to_str().expect("utf-8 path"),
        "--tool-output-chars",
        "10",
    ]);
    let segment = std::fs::read_dir(corpus.join("segments"))
        .expect("read segments")
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .find(|path| path.extension().and_then(|value| value.to_str()) == Some("corpus"))
        .expect("a segment");
    let text = std::fs::read_to_string(segment).expect("read segment");
    let headers = text
        .lines()
        .filter(|line| line.starts_with("@ebira\t"))
        .collect::<Vec<_>>();
    assert_eq!(headers.len(), 2, "{text}");
    assert!(
        headers[0].contains("\tkind=output\t") && headers[0].contains("\tcut=1\t"),
        "{}",
        headers[0]
    );
    assert!(headers[1].contains("\tcut=0\t"), "{}", headers[1]);
    std::fs::remove_dir_all(root).expect("remove temp directory");
}

#[test]
fn a_log_gets_its_source_id_once_it_holds_a_record() {
    let root =
        std::env::temp_dir().join(format!("ebira-surface-registration-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let copies = root.join("copies");
    std::fs::create_dir_all(&copies).expect("create copy directory");
    let log = copies.join("session.jsonl");
    std::fs::write(&log, "").expect("write empty log");
    let corpus = root.join("corpus");
    let corpus = corpus.to_str().expect("utf-8 path");
    run(&[
        "sync",
        "--source",
        copies.to_str().expect("utf-8 path"),
        "--corpus",
        corpus,
    ]);
    let empty = run(&["status", "--corpus", corpus]);
    assert!(
        empty.contains("\"sources\":0"),
        "an empty log outside .codex is not registered yet: {empty}"
    );
    std::fs::write(
        &log,
        concat!(
            r#"{"type":"event_msg","timestamp":"2026-08-16T00:00:00Z","payload":{"type":"user_message","message":"first words"}}"#,
            "\n"
        ),
    )
    .expect("write the first record");
    run(&["sync", "--corpus", corpus]);
    let said = run(&["said", "--corpus", corpus]);
    assert!(
        said.contains("first words")
            && said.contains("\"source_id\":\"codex-")
            && said.contains("\"app\":\"codex\""),
        "{said}"
    );
    std::fs::remove_dir_all(root).expect("remove temp directory");
}

#[test]
fn options_take_only_what_the_corpus_holds() {
    let fixture = Fixture::new("options");
    let corpus = fixture.corpus();
    let kind = run_failure(&[
        "search", "--corpus", &corpus, "--query", "probe", "--kind", "message",
    ]);
    assert!(
        kind.contains("--kind must be user|assistant|command|output|patch|summary|unknown|invalid"),
        "{kind}"
    );
    run(&[
        "search", "--corpus", &corpus, "--query", "probe", "--sender", "unknown",
    ]);
    let map = run_failure(&["timeline", "--corpus", &corpus, "--session", "s1"]);
    assert!(map.contains("need --date"), "{map}");

    let absent = fixture.path().join("absent");
    let nothing = run_failure(&[
        "sync",
        "--corpus",
        &corpus,
        "--rebuild-source",
        absent.to_str().expect("utf-8 path"),
    ]);
    assert!(
        nothing.contains("--rebuild-source names no log that this sync reads"),
        "{nothing}"
    );
    let directory = run(&[
        "sync",
        "--corpus",
        &corpus,
        "--rebuild-source",
        fixture.path().to_str().expect("utf-8 path"),
    ]);
    assert!(
        directory.contains("\"sources_processed\":1") && directory.contains("\"sources_reused\":0"),
        "a directory names every log under it: {directory}"
    );
}

#[test]
fn every_result_names_a_record_the_same_way() {
    let fixture = Fixture::new("one-shape");
    let corpus = fixture.corpus();
    let log = fixture.path().join("log.jsonl");
    let log = log.to_str().expect("utf-8 path");
    let search = run(&["search", "--corpus", &corpus, "--query", "probe"]);
    let first_ref = &search[search.find("\"source_ref\":{").expect("a match")..];
    let value = |key: &str| {
        let start = first_ref.find(&format!("\"{key}\":")).expect("key") + key.len() + 3;
        first_ref[start..]
            .split([',', '}'])
            .next()
            .expect("value")
            .trim_matches('"')
            .to_string()
    };
    let (source_id, byte_start, byte_len) =
        (value("source_id"), value("byte_start"), value("byte_len"));
    let outputs = [
        search.clone(),
        run(&["history", "--corpus", &corpus, "--query", "probe"]),
        run(&["said", "--corpus", &corpus]),
        run(&["resume", "--corpus", &corpus]),
        run(&["resume", "--corpus", &corpus, "--brief"]),
        run(&["timeline", "--corpus", &corpus]),
        run(&["timeline", "--corpus", &corpus, "--date", "2026-08-16"]),
        run(&[
            "follow",
            "--corpus",
            &corpus,
            "--source",
            log,
            "--after-byte",
            "0",
            "--seconds",
            "0",
            "--sender",
            "any",
        ]),
        run(&[
            "context",
            "--corpus",
            &corpus,
            "--source-id",
            &source_id,
            "--byte-start",
            &byte_start,
            "--byte-len",
            &byte_len,
        ]),
    ];
    let mut references = 0;
    for output in &outputs {
        for (at, marker) in output.match_indices("\"source_ref\":") {
            let object = &output[at + marker.len()..];
            let object = &object[..=object.find('}').expect("an object")];
            assert_eq!(
                top_level_keys(object),
                ["source_id", "source_path", "line", "byte_start", "byte_len"],
                "{output}"
            );
            references += 1;
        }
        assert!(
            !output.contains("\":\"\""),
            "a value that is not there is null: {output}"
        );
    }
    assert!(references >= outputs.len(), "{references} references");
}

#[test]
fn commits_are_the_names_that_start_one_commit() {
    let fixture = Fixture::new("commit-names");
    let repo = fixture.path().join("repo");
    std::fs::create_dir_all(&repo).expect("create repository directory");
    let git = |args: &[&str]| {
        let output = Command::new("git")
            .args(args)
            .current_dir(&repo)
            .env("GIT_AUTHOR_NAME", "test")
            .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
            .env("GIT_COMMITTER_NAME", "test")
            .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
            // Keep the tested abbreviation stable and containing a hexadecimal letter.
            .env("GIT_AUTHOR_DATE", "2026-08-16T00:00:00Z")
            .env("GIT_COMMITTER_DATE", "2026-08-16T00:00:00Z")
            .output()
            .expect("git runs");
        assert!(output.status.success(), "git {args:?} failed");
        String::from_utf8(output.stdout).expect("git writes UTF-8")
    };
    git(&["init", "--quiet"]);
    git(&["commit", "--quiet", "--allow-empty", "-m", "first change"]);
    git(&["commit", "--quiet", "--allow-empty", "-m", "second change"]);
    let first = git(&["rev-parse", "HEAD~1"]).trim().to_string();
    let log = fixture.path().join("commits.jsonl");
    std::fs::write(
        &log,
        format!(
            concat!(
                r#"{{"type":"note","text":"landed {} and also deadbeefcafe0"}}"#,
                "\n"
            ),
            &first[..9]
        ),
    )
    .expect("write log");
    let corpus = fixture.corpus();
    run(&[
        "sync",
        "--corpus",
        &corpus,
        "--source",
        log.to_str().expect("utf-8 path"),
    ]);
    let commits = run(&[
        "commits",
        "--corpus",
        &corpus,
        "--repo",
        repo.to_str().expect("utf-8 path"),
    ]);
    assert!(
        commits.contains("\"total_commits\":1")
            && commits.contains(&format!("\"commit\":\"{first}\""))
            && commits.contains("\"subject\":\"first change\"")
            && commits.contains("\"mentions_seen\":1"),
        "{commits}"
    );
}

/// A reader started while a writer holds the corpus waits for it, and only then checks the
/// corpus: here the catalog is missing while the writer works, as it can be mid-sync.
#[test]
fn readers_wait_for_a_writer_before_checking_the_corpus() {
    let fixture = Fixture::new("reader-waits");
    let corpus = fixture.corpus();
    let catalog = fixture.path().join("corpus").join("sources.tsv");
    let saved = std::fs::read(&catalog).expect("read catalog");
    let lock = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(fixture.path().join("corpus").join("ebira.lock"))
        .expect("open the lock file");
    lock.lock().expect("hold the corpus as a writer");
    std::fs::remove_file(&catalog).expect("remove catalog");
    let log = fixture.path().join("log.jsonl");
    let readers = [
        vec!["status", "--corpus", &corpus],
        vec!["search", "--corpus", &corpus, "--query", "probe"],
        vec![
            "follow",
            "--corpus",
            &corpus,
            "--source",
            log.to_str().expect("utf-8 path"),
            "--seconds",
            "0",
        ],
    ]
    .map(|args| {
        ebira()
            .args(&args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("start ebira")
    });
    std::thread::sleep(std::time::Duration::from_millis(300));
    std::fs::write(&catalog, saved).expect("restore catalog");
    lock.unlock().expect("release the corpus");
    for reader in readers {
        let output = reader.wait_with_output().expect("ebira finishes");
        assert!(
            output.status.success(),
            "a reader checked the corpus before the writer was done: {}",
            String::from_utf8_lossy(&output.stdout)
        );
    }
}

#[test]
fn a_replaced_log_is_not_read_through_old_references() {
    let fixture = Fixture::new("replaced-log");
    let corpus = fixture.corpus();
    let log = fixture.path().join("log.jsonl");
    let search = run(&["search", "--corpus", &corpus, "--query", "surface probe"]);
    let reference = &search[search.find("\"source_ref\":{").expect("a match")..];
    let value = |key: &str| {
        let start = reference.find(&format!("\"{key}\":")).expect("key") + key.len() + 3;
        reference[start..]
            .split([',', '}'])
            .next()
            .expect("value")
            .trim_matches('"')
            .to_string()
    };
    let (source_id, byte_start, byte_len) =
        (value("source_id"), value("byte_start"), value("byte_len"));

    // Another file, longer than the first, takes the log's place.
    let replacement = fixture.path().join("replacement.jsonl");
    let other = r#"{"type":"turn_started","session_id":"s9","turn_id":"t9","timestamp":"2026-08-17T00:00:00Z","cwd":"elsewhere","note":"replacement words replacement words"}"#;
    std::fs::write(
        &replacement,
        format!("{other}\n{other}\n{other}\n{other}\n"),
    )
    .expect("write");
    std::fs::rename(&replacement, &log).expect("replace the log");

    let context = run(&[
        "context",
        "--corpus",
        &corpus,
        "--source-id",
        &source_id,
        "--byte-start",
        &byte_start,
        "--byte-len",
        &byte_len,
    ]);
    assert!(
        context.contains("\"disposition\":\"source_changed_since_projection\"")
            && context.contains("\"raw\":null")
            && !context.contains("replacement words"),
        "an old reference does not read another file's bytes: {context}"
    );
    let raw = run(&[
        "search",
        "--corpus",
        &corpus,
        "--query",
        "replacement words",
        "--raw",
    ]);
    assert!(
        raw.contains("\"total_candidates\":0")
            && raw.contains("\"absence_settled_through\":null")
            && raw.contains("\"action\":\"sync\""),
        "a raw search does not pair old headers with a replaced log: {raw}"
    );
}

#[test]
fn a_partial_catalog_never_extends_the_committed_scope() {
    use std::fs;
    let pending = Fixture::new("pending-input");
    mark_other_as_retired(&pending.corpus());
    let pending_dir = PathBuf::from(pending.corpus());
    let text = fs::read_to_string(pending_dir.join("sources.tsv")).unwrap();
    let row = text
        .lines()
        .nth(1)
        .unwrap()
        .split('\t')
        .take(21)
        .collect::<Vec<_>>()
        .join("\t");
    let partial = format!("#ebira-sources\tv=8\ttz=+00:00\trules=8\n{row}\n");
    for state in ["first", "upgrade", "current"] {
        let fixture = Fixture::new(&format!("interrupted-{state}"));
        let dir = PathBuf::from(fixture.corpus());
        let corpus = fixture.corpus();
        if state == "first" {
            fs::remove_dir_all(&dir).unwrap();
            fs::create_dir(&dir).unwrap();
        } else if state == "upgrade" {
            let catalog = dir.join("sources.tsv");
            let data = fs::read_to_string(&catalog).unwrap();
            let row = data
                .lines()
                .nth(1)
                .unwrap()
                .split('\t')
                .take(21)
                .collect::<Vec<_>>()
                .join("\t");
            fs::write(
                catalog,
                format!("#ebira-sources\tv=8\ttz=+09:00\trules=8\n{row}\n"),
            )
            .unwrap();
        }
        fs::write(dir.join("sources.tsv.partial"), &partial).unwrap();
        fs::copy(
            pending_dir.join("source-inputs.tsv"),
            dir.join("source-inputs.tsv.partial"),
        )
        .unwrap();
        run_failure(&["search", "--query", "surface", "--corpus", &corpus]);
        if state == "first" {
            let defaults = fixture.root.join(".codex/sessions");
            fs::create_dir_all(&defaults).unwrap();
            fs::copy(
                pending.root.join("log.jsonl"),
                defaults.join("unrelated.jsonl"),
            )
            .unwrap();
            let refused = ebira_with_home(&fixture.root)
                .args(["sync", "--corpus", &corpus])
                .output()
                .unwrap();
            assert!(!refused.status.success());
            assert!(String::from_utf8_lossy(&refused.stderr).contains("--source"));
            assert!(!dir.join("sources.tsv").exists());
            run(&[
                "sync",
                "--corpus",
                &corpus,
                "--source",
                fixture.root.join("log.jsonl").to_str().unwrap(),
            ]);
        }
        for _ in 0..2 {
            assert!(run(&["sync", "--corpus", &corpus]).contains(r#""sources_seen":1"#));
            let catalog = fs::read_to_string(dir.join("sources.tsv")).unwrap();
            assert_eq!(catalog.lines().count(), 2);
            assert!(!catalog.contains("pending-input") && !catalog.contains("unrelated.jsonl"));
        }
    }
}

#[test]
fn unknown_catalogs_are_never_used_for_input_or_overwritten() {
    use std::fs;
    let fixture = Fixture::new("foreign-table");
    let dir = fixture.root.join("unrelated");
    fs::create_dir(&dir).unwrap();
    let corpus = dir.to_str().unwrap();
    let log = fixture.root.join("log.jsonl");
    let log = log.to_str().unwrap();
    let catalog = dir.join("sources.tsv");
    let table = format!("name\tcategory\tpath\nPhoto\tother\t{log}\n");
    for data in [
        "",
        "data\n",
        &table,
        "#ebira-sources\tv=99\ttz=+00:00\trules=1\n",
    ] {
        fs::write(&catalog, data).unwrap();
        for args in [
            vec!["sync", "--corpus", corpus],
            vec!["sync", "--corpus", corpus, "--source", log],
            vec!["sync", "--rebuild", "--corpus", corpus, "--source", log],
        ] {
            run_failure(&args);
            assert_eq!(fs::read_to_string(&catalog).unwrap(), data);
            assert!(!dir.join("segments").exists());
        }
    }
    fs::write(
        &catalog,
        format!("#ebira-sources\tv=8\ttz=+00:00\nr\tother\t{log}\n"),
    )
    .unwrap();
    run_failure(&["sync", "--corpus", corpus]);
    assert!(!dir.join("segments").exists());
}

#[test]
fn cleanup_is_limited_to_registered_segments() {
    use std::fs;
    let fixture = Fixture::new("cleanup");
    let dir = fixture.root.join("separate");
    let names = [
        "corpus/unrelated.corpus",
        "segments/unrelated.corpus",
        "segments/unrelated.corpus.partial",
        "segments/other-0123456789abcdef--1-2.corpus",
    ];
    for name in names {
        let path = dir.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, "keep").unwrap();
    }
    let corpus = dir.to_str().unwrap();
    run_failure(&[
        "sync",
        "--rebuild",
        "--source",
        dir.join("missing.jsonl").to_str().unwrap(),
        "--corpus",
        corpus,
    ]);
    run(&[
        "sync",
        "--source",
        "examples/codex-session.jsonl",
        "--corpus",
        corpus,
    ]);
    run(&[
        "sync",
        "--rebuild",
        "--source",
        fixture.root.join("log.jsonl").to_str().unwrap(),
        "--corpus",
        corpus,
    ]);
    for name in names {
        assert_eq!(fs::read_to_string(dir.join(name)).unwrap(), "keep");
    }
    for flag in [&["--corpus", ""][..], &["--corpus="]] {
        let result = ebira()
            .current_dir(&fixture.root)
            .args(["sync", "--rebuild", "--source", "log.jsonl"])
            .args(flag)
            .output()
            .unwrap();
        assert_eq!(result.status.code(), Some(1));
        assert!(!fixture.root.join("ebira.lock").exists());
    }
}

#[test]
fn invalid_force_paths_leave_no_pending_inputs() {
    let fixture = Fixture::new("invalid-force");
    let corpus = fixture.corpus();
    run_failure(&[
        "sync",
        "--source",
        "examples/codex-session.jsonl",
        "--rebuild-source",
        "missing.jsonl",
        "--corpus",
        &corpus,
    ]);
    assert!(!Path::new(&corpus)
        .join("source-inputs.tsv.partial")
        .exists());
    assert!(run(&["sync", "--corpus", &corpus]).contains(r#""sources_seen":1"#));
}

#[test]
fn truncated_segments_are_incomplete_then_rebuilt() {
    use std::fs;
    let fixture = Fixture::new("truncated");
    let corpus = fixture.corpus();
    for size in [1, 0] {
        let segment = fs::read_dir(Path::new(&corpus).join("segments"))
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        fs::OpenOptions::new()
            .write(true)
            .open(&segment)
            .unwrap()
            .set_len(size)
            .unwrap();
        assert!(run(&["status", "--corpus", &corpus]).contains(r#""incomplete_sources":1"#));
        assert!(run(&["sync", "--corpus", &corpus]).contains(r#""sources_processed":1"#));
        assert!(run(&["search", "--query", "surface", "--corpus", &corpus])
            .contains(r#""total_candidates":1"#));
    }
}

#[test]
fn migration_preserves_preview_and_offset_unless_overridden() {
    let fixture = Fixture::new("migrate-settings");
    let corpus = fixture.corpus();
    let file = Path::new(&corpus).join("sources.tsv");
    let old = std::fs::read_to_string(&file).unwrap();
    let mut row = old
        .lines()
        .nth(1)
        .unwrap()
        .split('\t')
        .take(21)
        .collect::<Vec<_>>();
    row[15] = "0";
    std::fs::write(
        &file,
        format!(
            "#ebira-sources\tv=8\ttz=+09:00\trules=8\n{}\n",
            row.join("\t")
        ),
    )
    .unwrap();
    let sync = ebira()
        .env_remove("EBIRA_TZ_OFFSET")
        .args(["sync", "--corpus", &corpus])
        .output()
        .unwrap();
    assert!(sync.status.success(), "{sync:?}");
    let current = std::fs::read_to_string(&file).unwrap();
    assert!(current.lines().next().unwrap().contains("tz=+09:00"));
    assert_eq!(
        current.lines().nth(1).unwrap().split('\t').nth(15),
        Some("0")
    );
    let changed = ebira()
        .env("EBIRA_TZ_OFFSET", "+00:00")
        .args([
            "sync",
            "--rebuild",
            "--corpus",
            &corpus,
            "--tool-output-chars",
            "150",
        ])
        .output()
        .unwrap();
    assert!(changed.status.success(), "{changed:?}");
    let current = std::fs::read_to_string(file).unwrap();
    assert!(current.lines().next().unwrap().contains("tz=+00:00"));
    assert_eq!(
        current.lines().nth(1).unwrap().split('\t').nth(15),
        Some("150")
    );
}

#[test]
fn a_foreign_segment_cannot_be_deleted_by_copying_an_active_source_id() {
    let fixture = Fixture::new("same-prefix");
    let dir = PathBuf::from(fixture.corpus());
    let catalog = std::fs::read_to_string(dir.join("sources.tsv")).unwrap();
    let id = catalog.lines().nth(1).unwrap().split('\t').next().unwrap();
    let foreign = dir.join("segments").join(format!("{id}--100-200.corpus"));
    std::fs::write(&foreign, b"keep this file").unwrap();
    run_failure(&["sync", "--corpus", &fixture.corpus(), "--rebuild"]);
    assert_eq!(std::fs::read(foreign).unwrap(), b"keep this file");
}
