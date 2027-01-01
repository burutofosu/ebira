//! Cross-command checks for record identity, context, and date boundaries.
use std::fs;
use std::path::PathBuf;
use std::process::Command;

const EBIRA: &str = env!("CARGO_BIN_EXE_ebira");
const META: &str =
    r#"{"type":"session_meta","payload":{"id":"first","cwd":"/one","source":"cli"}}"#;
const OK: &str = r#"{"timestamp":"2026-10-02T00:00:02Z","type":"event_msg","payload":{"type":"user_message","message":"OK"}}"#;
const REPLY: &str = r#"{"timestamp":"2026-10-02T00:00:03Z","type":"event_msg","payload":{"type":"agent_message","message":"Reply text"}}"#;

struct Logs {
    root: PathBuf,
    path: PathBuf,
}

impl Logs {
    fn new(name: &str, records: &[&str]) -> Self {
        let root = std::env::temp_dir().join(format!("ebira-search-{name}-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        let path = root.join(".codex/sessions/rollout-log.jsonl");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, records.join("\n") + "\n").unwrap();
        let logs = Logs { root, path };
        logs.run(&[
            "sync",
            "--source",
            logs.path.parent().unwrap().to_str().unwrap(),
        ]);
        logs
    }

    fn run(&self, args: &[&str]) -> String {
        self.invoke(Command::new(EBIRA), args)
    }

    fn invoke(&self, mut command: Command, args: &[&str]) -> String {
        let output = command
            .args(args)
            .env("HOME", &self.root)
            .env("USERPROFILE", &self.root)
            .env("CODEX_HOME", self.root.join(".codex"))
            .env("EBIRA_CORPUS", self.root.join("index"))
            .env("EBIRA_TZ_OFFSET", "+00:00")
            .output()
            .unwrap();
        assert!(output.status.success(), "{args:?}: {output:?}");
        String::from_utf8(output.stdout).unwrap()
    }
}

impl Drop for Logs {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

#[test]
fn equal_messages_in_different_sessions_keep_separate_context() {
    let next = META.replace("first", "second").replace("/one", "/two");
    let logs = Logs::new("sessions", &[META, OK, REPLY, &next, OK]);
    let all = logs.run(&["said"]);
    assert!(all.contains(r#""total_messages":2"#), "{all}");
    for path in ["/one", "/two"] {
        let sessions = logs.run(&["sessions", "--cwd", path]);
        assert!(sessions.contains(r#""total_sessions":1"#), "{sessions}");
    }
    let second = logs.run(&["said", "--session", "second", "--context"]);
    assert!(
        second.contains(r#""context":{"before":null,"after":null}"#),
        "{second}"
    );
}

#[test]
fn question_identity_is_preserved_across_pages() {
    let answer = concat!(
        r#"{"type":"response_item","payload":{"type":"function_call","name":"request_user_input","call_id":"one","arguments":"{\"questions\":[{\"id\":\"x\",\"question\":\"OK?\"}]}"}}"#,
        "\n",
        r#"{"type":"response_item","timestamp":"2026-10-02T00:00:02Z","payload":{"type":"function_call_output","call_id":"one","output":"{\"answers\":{\"x\":{\"answers\":[\"Yes\"]}}}"}}"#
    );
    let logs = Logs::new(
        "questions",
        &[META, answer, &answer.replace("one", "two"), REPLY],
    );
    for limit in ["1", "2"] {
        let said = logs.run(&["said", "--context", "--limit", limit]);
        assert!(said.contains(r#""total_messages":2"#), "{said}");
        let first = said.split_once(r#""context":"#).unwrap().1;
        assert!(
            first.starts_with(r#"{"before":null,"after":{"text":"Reply text""#),
            "{said}"
        );
    }
    let older = logs.run(&["said", "--context", "--offset", "1"]);
    assert!(older.contains(r#""after":null"#), "{older}");
}

#[test]
fn context_budget_counts_unicode_characters_and_keeps_the_question() {
    let user = OK.replace("OK", "確認する");
    let logs = Logs::new(
        "budget",
        &[META, &REPLY.replace("Reply text", "前の返答"), &user, REPLY],
    );
    let tiny = logs.run(&["said", "--context", "--max-chars", "2"]);
    assert!(
        tiny.contains(r#""text":"確認","chars":4,"text_truncated":true"#),
        "{tiny}"
    );
    assert!(
        tiny.contains(r#""context":{"before":null,"after":null}"#),
        "{tiny}"
    );
    let short = logs.run(&["said", "--context", "--max-chars", "8"]);
    for value in ["確認する", "返答", "Re"] {
        assert!(short.contains(&format!(r#""text":"{value}""#)), "{short}");
    }
}

#[test]
fn unknown_dates_sort_last_and_date_counts_respect_time_bounds() {
    let late = OK.replace("00:00:02", "22:30:00").replace("OK", "night");
    let unknown = OK
        .replace("2026-10-02T00:00:02Z", "")
        .replace("OK", "undated message");
    let logs = Logs::new("dates", &[META, OK, &late, &unknown]);
    for order in ["asc", "desc"] {
        let said = logs.run(&["said", "--order", order]);
        assert!(
            said.find("night").unwrap() < said.find("undated message").unwrap(),
            "{said}"
        );
    }
    let empty = logs.run(&["timeline", "--from", "2026-10-02T23:00:00Z"]);
    assert!(empty.contains(r#""date_count":0"#), "{empty}");
    let from = "2026-10-03T07:30:00+09:00";
    let to = "2026-10-02T22:30:00Z";
    let map = logs.run(&["timeline", "--from", from, "--to", to]);
    assert!(
        map.contains(r#""event_count":1,"session_run_occurrences":1,"source_count":1,"runs":1"#),
        "{map}"
    );
    assert_eq!(
        map.matches(r#""timestamp":"2026-10-02T22:30:00Z""#).count(),
        2,
        "{map}"
    );
    let events = logs.run(&[
        "timeline",
        "--date",
        "2026-10-02",
        "--from",
        from,
        "--to",
        to,
    ]);
    assert!(events.contains(r#""total_events":1"#), "{events}");
    let early = logs.run(&["timeline", "--to", "2026-10-02T01:00:00Z"]);
    assert!(
        early.contains(r#""event_count":1"#) && !early.contains("22:30:00"),
        "{early}"
    );
}

#[test]
fn a_rewritten_neighbour_cannot_borrow_the_original_sender_or_time() {
    let original = OK.replace("OK", "original");
    let logs = Logs::new("rewrite", &[META, &original, REPLY]);
    let said = logs.run(&["said"]);
    let id = said
        .split_once(r#""source_id":""#)
        .unwrap()
        .1
        .split('"')
        .next()
        .unwrap();
    let changed = original
        .replace("user_message", "agent_message")
        .replace("original", "changed");
    assert_eq!(changed.len(), original.len());
    fs::write(&logs.path, format!("{META}\n{changed}\n{REPLY}\n{OK}\n")).unwrap();
    for operation in ["search", "history"] {
        let raw = logs.run(&[
            operation, "--query", "changed", "--raw", "--sender", "human",
        ]);
        assert!(
            raw.contains(r#""unreadable_records":1"#) && raw.contains(r#""matches":[]"#),
            "{raw}"
        );
        assert!(raw.contains(r#""absence_settled_through":null"#), "{raw}");
    }
    for format in ["json", "text"] {
        for (start, len, flag) in [
            (0, META.len() + 1, "--after"),
            (META.len() + original.len() + 2, REPLY.len() + 1, "--before"),
        ] {
            let result = logs.run(&[
                "context",
                "--source-id",
                id,
                "--byte-start",
                &start.to_string(),
                "--byte-len",
                &len.to_string(),
                flag,
                "1",
                "--format",
                format,
            ]);
            assert!(
                result.contains("source_changed_since_projection")
                    && !result.contains("agent_message"),
                "{result}"
            );
        }
    }
}

#[test]
fn raw_hits_are_checked_through_the_end_of_a_long_record() {
    let row = OK.replace("OK", &format!("found early {} old", "x".repeat(100_000)));
    let logs = Logs::new("streaming", &[META, &row]);
    let query = [
        "search",
        "--raw",
        "--query",
        "found early",
        "--format",
        "text",
    ];
    let before = logs.run(&query);
    assert!(before.contains("human (user"), "{before}");
    // Same time, sender and byte count. Only the tail beyond the matched chunk changed.
    let changed = row.replace(" old", " new");
    fs::write(&logs.path, format!("{META}\n{changed}\n{REPLY}\n")).unwrap();
    let after = logs.run(&query);
    assert!(
        !after.contains("human (user") && after.contains("ebira sync"),
        "{after}"
    );
}

#[test]
#[cfg(unix)]
fn raw_search_closes_previous_logs_on_parallel_and_deep_pages() {
    let logs = Logs::new("descriptors", &[META, OK]);
    for i in 1..135 {
        fs::write(
            logs.path.with_file_name(format!("log-{i}.jsonl")),
            format!("{META}\n{OK}\n"),
        )
        .unwrap();
    }
    logs.run(&["sync"]);
    for offset in ["0", "4200"] {
        let mut command = Command::new("sh");
        command.args(["-c", r#"ulimit -n 48 && exec "$@""#, "sh", EBIRA]);
        let raw = logs.invoke(
            command,
            &["search", "--raw", "--query", "OK", "--offset", offset],
        );
        assert!(
            raw.contains(r#""total_candidates":135"#) && raw.contains(r#""unreachable_sources":0"#),
            "{raw}"
        );
    }
}

#[test]
fn earlier_metadata_rewrites_invalidate_inherited_classification() {
    let meta = META.replace("\"source\":", "\"source\": ");
    let logs = Logs::new("earlier-metadata", &[&meta, OK]);
    let said = logs.run(&["said"]);
    let id = said
        .split_once(r#""source_id":""#)
        .unwrap()
        .1
        .split('"')
        .next()
        .unwrap();
    let changed = meta.replace(": \"cli\"", ":\"exec\"");
    assert_ne!(meta, changed);
    assert_eq!(meta.len(), changed.len());
    fs::write(&logs.path, format!("{changed}\n{OK}\n{REPLY}\n")).unwrap();
    let raw = logs.run(&["search", "--raw", "--sender", "human", "--query", "OK"]);
    assert!(
        raw.contains(r#""matches":[]"#) && raw.contains(r#""absence_settled_through":null"#),
        "{raw}"
    );
    let context = logs.run(&[
        "context",
        "--source-id",
        id,
        "--byte-start",
        &(meta.len() + 1).to_string(),
        "--byte-len",
        &(OK.len() + 1).to_string(),
        "--format",
        "text",
    ]);
    assert!(
        context.contains("source_changed_since_projection"),
        "{context}"
    );
}
