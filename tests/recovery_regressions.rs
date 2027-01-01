//! Recovery and tailing must agree across a sync boundary.
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Output};

const META: &str =
    r#"{"type":"session_meta","payload":{"id":"thread","cwd":"/live","source":"cli"}}"#;
const START: &str = r#"{"type":"event_msg","payload":{"type":"task_started","turn_id":"live"}}"#;
const END: &str = r#"{"type":"event_msg","payload":{"type":"task_complete","turn_id":"live"}}"#;
const REQUEST: &str = r#"{"timestamp":"2026-09-01T00:00:00Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"hello"}]}}"#;
const PROMPT: &str = r#"{"timestamp":"2026-09-01T00:00:00Z","type":"event_msg","payload":{"type":"user_message","message":"hello"}}"#;
const REPLY: &str = r#"{"timestamp":"2026-09-01T00:01:00Z","type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"reply one"}]}}"#;
const EVENT: &str = r#"{"timestamp":"2026-09-01T00:01:00Z","type":"event_msg","payload":{"type":"agent_message","message":"reply one"}}"#;

struct Fixture {
    root: PathBuf,
    log: PathBuf,
}

impl Fixture {
    fn new(name: &str) -> Self {
        let root =
            std::env::temp_dir().join(format!("ebira-recover-{name}-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        let log = root.join("thread.jsonl");
        Self { root, log }
    }

    fn append(&self, bytes: &str) {
        OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.log)
            .unwrap()
            .write_all(bytes.as_bytes())
            .unwrap();
    }

    fn invoke(&self, args: &[&str]) -> Output {
        let mut command = Command::new(env!("CARGO_BIN_EXE_ebira"));
        command
            .args(args)
            .arg("--corpus")
            .arg(self.root.join("index"));
        if args[0] == "sync" || (args[0] == "follow" && !args.contains(&"--session")) {
            command.arg("--source").arg(&self.log);
        }
        command.output().unwrap()
    }

    fn run(&self, args: &[&str]) -> String {
        let output = self.invoke(args);
        assert!(output.status.success(), "{args:?}: {output:?}");
        String::from_utf8(output.stdout).unwrap()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

#[test]
fn paired_messages_keep_the_task_across_checkpoints_in_either_order() {
    for (name, a, b, c, d) in [
        ("event-first", PROMPT, REQUEST, EVENT, REPLY),
        ("item-first", REQUEST, PROMPT, REPLY, EVENT),
    ] {
        let logs = Fixture::new(name);
        logs.append(&format!("{META}\n{START}\n{a}\n"));
        logs.run(&["sync"]);
        logs.append(&format!("{b}\n{c}\n{d}\n{END}\n"));
        let sync = logs.run(&["sync"]);
        assert!(sync.contains(r#""sources_appended":1"#), "{sync}");
        for mode in ["incremental", "rebuild"] {
            if mode == "rebuild" {
                logs.run(&["sync", "--rebuild"]);
            }
            let resume = logs.run(&["resume"]);
            let current = resume.split(r#""previous_turn":"#).next().unwrap();
            for field in [
                r#""latest_turn_id":"live""#,
                r#""user_messages_seen":1"#,
                r#""assistant_messages_seen":1"#,
                r#""completed":true"#,
            ] {
                assert!(
                    current.contains(field),
                    "{mode}: {field} absent in {current}"
                );
            }
            for result in [
                logs.run(&["resume", "--brief"]),
                logs.run(&[
                    "follow",
                    "--sender",
                    "assistant",
                    "--after-byte",
                    "0",
                    "--seconds",
                    "0",
                ]),
            ] {
                assert_eq!(result.matches("reply one").count(), 1, "{result}");
            }
        }
    }
}

#[test]
fn native_answers_and_local_shell_calls_belong_to_the_open_task() {
    let logs = Fixture::new("choice");
    let ask = r#"{"type":"response_item","payload":{"type":"function_call","name":"request_user_input","call_id":"question","arguments":"{\"questions\":[{\"id\":\"q\"}]}"}}"#;
    let answer = r#"{"type":"response_item","payload":{"type":"function_call_output","call_id":"question","output":"{\"answers\":{\"q\":{\"answers\":[\"Yes\"]}}}"}}"#;
    let shell = r#"{"type":"response_item","payload":{"type":"local_shell_call","action":{"type":"exec","command":["echo","example"]}}}"#;
    logs.append(&format!("{META}\n{START}\n{REQUEST}\n{ask}\n"));
    logs.run(&["sync"]);
    logs.append(&format!("{answer}\n{shell}\n{EVENT}\n{END}\n"));
    logs.run(&["sync"]);
    let full = logs.run(&["resume"]);
    let current = full.split(r#""previous_turn":"#).next().unwrap();
    for field in [
        r#""user_messages_seen":2"#,
        r#""assistant_messages_seen":1"#,
        r#""commands_seen":2"#,
    ] {
        assert!(current.contains(field), "{field} absent in {current}");
    }
    let brief = logs.run(&["resume", "--brief"]);
    for field in [
        r#""name":"local_shell_call""#,
        "echo",
        "example",
        "Yes",
        "reply one",
    ] {
        assert!(brief.contains(field), "{field} absent in {brief}");
    }
}

#[test]
fn embedded_history_keeps_array_text_without_changing_the_active_session_or_turn() {
    let logs = Fixture::new("history");
    let old = r#"{"type":"event_msg","payload":{"type":"task_started","turn_id":"old"}}"#;
    let compact = r#"{"type":"compacted","payload":{"message":"summary","replacement_history":[{"role":"assistant","turn_id":"old","session_id":"thread","cwd":"/wrong","content":[{"type":"output_text","text":"remember me"}]}]}}"#;
    logs.append(&format!("{META}\n{old}\n{START}\n{compact}\n{REQUEST}\n"));
    logs.run(&["sync"]);
    let full = logs.run(&["resume"]);
    assert!(
        full.contains(r#""latest_turn_id":"live""#) && full.contains(r#""session_id":"thread""#),
        "{full}"
    );
    let previous = full.split_once(r#""previous_turn":"#).unwrap().1;
    assert!(
        previous.contains("remember me") && previous.contains(r#""embedded_history":true"#),
        "{previous}"
    );
    let said = logs.run(&["said", "--session", "thread", "--cwd", "/live"]);
    assert!(said.contains("hello") && !said.contains("/wrong"), "{said}");
}

#[test]
fn follow_preserves_an_incomplete_line_then_reads_its_completion_once() {
    let logs = Fixture::new("partial");
    let prefix = format!("{META}\n{START}\n");
    logs.append(&prefix);
    logs.run(&["sync"]);
    let (left, right) = EVENT.split_at(EVENT.len() / 2);
    logs.append(left);
    let waiting = logs.run(&["follow", "--sender", "assistant", "--seconds", "0"]);
    assert!(
        waiting.contains(&format!(r#""after_byte":{},"#, prefix.len())),
        "{waiting}"
    );
    logs.append(&format!("{right}\n"));
    let received = logs.run(&[
        "follow",
        "--sender",
        "assistant",
        "--after-byte",
        &prefix.len().to_string(),
        "--seconds",
        "0",
    ]);
    assert!(received.contains("reply one"), "{received}");
    let next = fs::metadata(&logs.log).unwrap().len();
    logs.append(&format!("{REPLY}\n"));
    let duplicate = logs.run(&[
        "follow",
        "--sender",
        "assistant",
        "--after-byte",
        &next.to_string(),
        "--seconds",
        "0",
    ]);
    assert!(
        !duplicate.contains("reply one") && duplicate.contains("waiting"),
        "{duplicate}"
    );
    let too_long = logs.invoke(&["follow", "--seconds", &u64::MAX.to_string()]);
    assert_eq!(too_long.status.code(), Some(1), "{too_long:?}");
    assert!(String::from_utf8_lossy(&too_long.stderr).contains("--seconds"));
}

#[test]
fn rewritten_assistant_bytes_are_never_quoted_from_an_older_reference() {
    let logs = Fixture::new("rewrite");
    let original = format!("{META}\n{REQUEST}\n{REPLY}\n");
    logs.append(&original);
    logs.run(&["sync"]);
    fs::write(
        &logs.log,
        original.replace("reply one", "reply two") + END + "\n",
    )
    .unwrap();
    let brief = logs.run(&["resume", "--brief"]);
    assert!(
        !brief.contains("reply two") && brief.contains(r#""source_freshness":"rewritten""#),
        "{brief}"
    );
}

#[test]
fn generic_attachment_bytes_are_only_found_by_raw_lookup() {
    let logs = Fixture::new("attachments");
    logs.append(r#"{"type":"user","message":{"role":"user","content":[{"type":"text","text":"readable"},{"type":"image","source":{"type":"base64","media_type":"image/png","data":"BASE64_MARKER"}},{"type":"image_url","image_url":{"url":"data:image/png;base64,BASE64_MARKER"}},{"type":"tool_use","input":{"file_path":"p.txt","content":"FILE_BODY"}}]}}
"#);
    logs.run(&["sync"]);
    for (word, count) in [("BASE64_MARKER", 0), ("FILE_BODY", 0), ("readable", 1)] {
        let output = logs.run(&["search", "--query", word]);
        assert!(
            output.contains(&format!(r#""total_candidates":{count}"#)),
            "{output}"
        );
    }
    let raw = logs.run(&["search", "--query", "BASE64_MARKER", "--raw"]);
    assert!(raw.contains(r#""total_candidates":1"#), "{raw}");
}

#[test]
fn quotes_from_another_session_or_an_unknown_turn_do_not_become_current_replies() {
    let logs = Fixture::new("history-scope");
    let foreign = META.replace("thread", "other");
    let compact = r#"{"type":"compacted","payload":{"message":"summary","replacement_history":[{"role":"assistant","session_id":"other","content":[{"type":"output_text","text":"foreign-A"}]},{"role":"assistant","session_id":"other","turn_id":"live","content":[{"type":"output_text","text":"foreign-B"}]},{"role":"assistant","content":[{"type":"output_text","text":"unassigned"}]},{"role":"assistant","turn_id":"live","content":[{"type":"output_text","text":"reply one"}]}]}}"#;
    logs.append(&format!(
        "{foreign}\n{START}\n{META}\n{START}\n{REQUEST}\n{REPLY}\n{compact}\n"
    ));
    logs.run(&["sync"]);
    for result in [
        logs.run(&["resume"]),
        logs.run(&["resume", "--session", "thread"]),
    ] {
        assert!(
            result.contains(r#""session_id":"thread""#)
                && result.contains(r#""assistant_messages_seen":1"#),
            "{result}"
        );
        assert!(
            !result.contains("foreign-") && !result.contains("unassigned"),
            "{result}"
        );
        assert!(
            result.contains("reply one") && result.contains("summary"),
            "{result}"
        );
    }
}

#[test]
fn a_session_filter_scopes_each_record_and_the_default_resume_uses_the_last_session() {
    let logs = Fixture::new("two-sessions");
    let foreign = META.replace("thread", "other");
    let old_user = PROMPT.replace("hello", "earlier prompt");
    let old_assistant = EVENT.replace("reply one", "earlier reply");
    logs.append(&format!(
        "{foreign}\n{START}\n{old_user}\n{old_assistant}\n{META}\n{START}\n{REQUEST}\n{REPLY}\n"
    ));
    logs.run(&["sync"]);
    for result in [
        logs.run(&["resume", "--brief"]),
        logs.run(&[
            "follow",
            "--session",
            "thread",
            "--sender",
            "any",
            "--seconds",
            "0",
            "--after-byte",
            "0",
        ]),
    ] {
        assert!(
            !result.contains("earlier") && result.contains("hello") && result.contains("reply one"),
            "{result}"
        );
    }
}

#[test]
fn identical_replies_in_different_turns_are_distinct() {
    let logs = Fixture::new("two-turns");
    let next = START.replace("live", "next");
    logs.append(&format!("{META}\n{START}\n{EVENT}\n{next}\n{REPLY}\n"));
    logs.run(&["sync"]);
    for result in [
        logs.run(&["resume", "--brief"]),
        logs.run(&[
            "follow",
            "--session",
            "thread",
            "--sender",
            "assistant",
            "--seconds",
            "0",
            "--after-byte",
            "0",
        ]),
    ] {
        assert_eq!(result.matches("reply one").count(), 2, "{result}");
    }
}

#[test]
fn two_forms_of_an_image_only_prompt_count_once() {
    let event = r#"{"timestamp":"2026-09-01T00:00:00Z","type":"event_msg","payload":{"type":"user_message","message":"","images":["data:image/png;base64,IMAGE_BYTES"]}}"#;
    let item = r#"{"timestamp":"2026-09-01T00:00:00Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_image","image_url":"data:image/png;base64,IMAGE_BYTES"}]}}"#;
    for (name, a, b) in [
        ("image-first", item, event),
        ("image-event-first", event, item),
    ] {
        let logs = Fixture::new(name);
        logs.append(&format!("{META}\n{START}\n{a}\n{b}\n{REPLY}\n{END}\n"));
        logs.run(&["sync"]);
        let full = logs.run(&["resume"]);
        assert!(
            full.contains(r#""user_messages_seen":1"#) && !full.contains("IMAGE_BYTES"),
            "{full}"
        );
        for result in [
            logs.run(&["resume", "--brief"]),
            logs.run(&["said"]),
            logs.run(&[
                "follow",
                "--sender",
                "human",
                "--seconds",
                "0",
                "--after-byte",
                "0",
            ]),
        ] {
            assert_eq!(result.matches(r#""images":1"#).count(), 1, "{result}");
        }
    }
}
