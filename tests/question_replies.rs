use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::process::Command;

const EXE: &str = env!("CARGO_BIN_EXE_ebira");
const QUESTION: &str = "AGENT_QUESTION /~|%\t日本語\nWhich option?";
const KEY: &str = "choice/~|%\t日本語\n";

fn quoted(text: &str) -> String {
    let mut value = String::from("\"");
    for c in text.chars() {
        match c {
            '"' => value.push_str("\\\""),
            '\\' => value.push_str("\\\\"),
            '\n' => value.push_str("\\n"),
            '\r' => value.push_str("\\r"),
            '\t' => value.push_str("\\t"),
            c => value.push(c),
        }
    }
    value.push('"');
    value
}

struct Fixture {
    root: PathBuf,
    source: PathBuf,
    corpus: PathBuf,
}

impl Fixture {
    fn new(name: &str) -> Self {
        let root =
            std::env::temp_dir().join(format!("ebira-question-{name}-{}", std::process::id()));
        let source = root.join(".codex/sessions/rollout-session.jsonl");
        fs::create_dir_all(source.parent().unwrap()).unwrap();
        let fixture = Self {
            corpus: root.join("corpus"),
            root,
            source,
        };
        fs::write(&fixture.source, Self::INITIAL).unwrap();
        fixture
    }

    const INITIAL: &'static str = concat!(
        r#"{"type":"session_meta","payload":{"id":"session","source":"vscode","originator":"Codex Desktop"}}"#,
        "\n",
        r#"{"type":"response_item","timestamp":"2026-10-02T00:00:00Z","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"INITIAL_PERSON_MESSAGE"}]}}"#,
        "\n"
    );

    fn call(id: &str, native: bool) -> String {
        let args = format!(
            "{{\"questions\":[{{\"id\":{},\"question\":{}}}]}}",
            quoted(KEY),
            quoted(QUESTION)
        );
        format!(
            "{{\"type\":\"response_item\",\"payload\":{{\"type\":\"function_call\",\"name\":{},\"call_id\":{},\"arguments\":{}}}}}\n",
            quoted(if native { "request_user_input" } else { "exec_command" }),
            quoted(id),
            quoted(&args)
        )
    }

    fn answer_map(values: &[&str]) -> String {
        format!(
            "{{{}:{{\"answers\":[{}]}}}}",
            quoted(KEY),
            values
                .iter()
                .map(|s| quoted(s))
                .collect::<Vec<_>>()
                .join(",")
        )
    }

    fn result(id: &str, answers: &str, error: bool) -> String {
        format!(
            "{{\"type\":\"response_item\",\"timestamp\":\"2026-10-02T00:00:02Z\",\"payload\":{{\"type\":\"function_call_output\",\"call_id\":{},\"is_error\":{},\"output\":{}}}}}\n",
            quoted(id),
            error,
            quoted(&format!("{{\"answers\":{answers}}}"))
        )
    }

    fn append(&self, text: &str) {
        self.append_bytes(text.as_bytes());
    }

    fn append_bytes(&self, bytes: &[u8]) {
        OpenOptions::new()
            .append(true)
            .open(&self.source)
            .unwrap()
            .write_all(bytes)
            .unwrap();
    }

    fn run(&self, args: &[&str]) -> String {
        let output = Command::new(EXE)
            .args(args)
            .arg("--corpus")
            .arg(&self.corpus)
            .env("HOME", self.root.join("empty-home"))
            .env("USERPROFILE", self.root.join("empty-home"))
            .env_remove("CODEX_HOME")
            .env_remove("EBIRA_CORPUS")
            .env_remove("EBIRA_TZ_OFFSET")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{args:?}: {} {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    }

    fn sync(&self) -> String {
        self.run(&["sync", "--source", self.source.to_str().unwrap()])
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

#[test]
fn native_question_answers_are_persons_words_and_keep_the_original_reference() {
    let fixture = Fixture::new("answers");
    let answer = format!(
        "PERSON_ANSWER 日本語\n{}\tkeep the ending",
        "long-answer ".repeat(70)
    );
    fixture.append(&Fixture::call("ask-1", true));
    let offset = fs::metadata(&fixture.source).unwrap().len();
    let record = Fixture::result("ask-1", &Fixture::answer_map(&[&answer]), false);
    fixture.append(&record);
    fixture.sync();
    let said = fixture.run(&["said", "--format", "text"]);
    assert!(
        said.contains(&answer),
        "answer must not be truncated as tool output: {said}"
    );
    assert!(!said.contains("AGENT_QUESTION"), "{said}");
    let listed = fixture.run(&["said"]);
    assert!(
        listed.contains("\"total_messages\":2") && listed.contains("\"via\":\"question_reply\""),
        "{listed}"
    );
    let found = fixture.run(&[
        "search",
        "--query",
        "PERSON_ANSWER",
        "--sender",
        "human",
        "--kind",
        "user",
        "--role",
        "user",
    ]);
    assert!(found.contains("\"total_candidates\":1"), "{found}");
    let source_id = found
        .split("\"source_id\":\"")
        .nth(1)
        .unwrap()
        .split('"')
        .next()
        .unwrap();
    let original = fixture.run(&[
        "context",
        "--source-id",
        source_id,
        "--byte-start",
        &offset.to_string(),
        "--byte-len",
        &record.len().to_string(),
    ]);
    assert!(
        original.contains(&quoted(&record)),
        "the source reference remains the full original record: {original}"
    );
    let readable = fixture.run(&[
        "context",
        "--source-id",
        source_id,
        "--byte-start",
        &offset.to_string(),
        "--byte-len",
        &record.len().to_string(),
        "--format",
        "text",
    ]);
    assert!(
        readable.contains(&answer) && readable.contains("human (user, via: question_reply)"),
        "{readable}"
    );
    assert!(
        !readable.contains("AGENT_QUESTION"),
        "answers keep their established author: {readable}"
    );
    let brief = fixture.run(&["resume", "--brief"]);
    assert!(
        brief.contains(&quoted(&answer)) && brief.contains("\"via\":\"question_reply\""),
        "{brief}"
    );
}

#[test]
fn pending_questions_survive_sync_reuse_and_an_incomplete_reply() {
    let fixture = Fixture::new("incremental");
    fixture.append(&Fixture::call("ask-1", true));
    fixture.sync();
    assert!(fixture.sync().contains("\"sources_reused\":1"));
    let answer = Fixture::result(
        "ask-1",
        &Fixture::answer_map(&["DEFERRED_PERSON_ANSWER"]),
        false,
    );
    // Even an incomplete UTF-8 character must wait for the complete JSONL record.
    let split = answer.find("日本語").unwrap() + 1;
    let (part, rest) = answer.as_bytes().split_at(split);
    fixture.append_bytes(part);
    assert!(fixture.sync().contains("\"partial_records\":1"));
    fixture.append_bytes(rest);
    fixture.sync();
    let said = fixture.run(&["said"]);
    assert!(
        said.contains("DEFERRED_PERSON_ANSWER") && said.contains("\"total_messages\":2"),
        "{said}"
    );
    assert!(fixture.sync().contains("\"sources_reused\":1"));
    assert!(fixture.run(&["said"]).contains("\"total_messages\":2"));
}

#[test]
fn follow_uses_question_checkpoints_and_replays_them_before_older_cursors() {
    let fixture = Fixture::new("follow");
    fixture.append(&Fixture::call("ask-1", true));
    fixture.sync();
    let cursor = fs::metadata(&fixture.source).unwrap().len().to_string();
    fixture.append(&Fixture::result(
        "ask-1",
        &Fixture::answer_map(&["FOLLOW_PERSON_ANSWER"]),
        false,
    ));
    let args = [
        "follow",
        "--source",
        fixture.source.to_str().unwrap(),
        "--after-byte",
        &cursor,
        "--seconds",
        "0",
        "--sender",
        "human",
    ];
    let unsynced = fixture.run(&args);
    assert!(
        unsynced.contains("FOLLOW_PERSON_ANSWER")
            && unsynced.contains("\"via\":\"question_reply\""),
        "{unsynced}"
    );
    fixture.sync();
    let indexed = fixture.run(&args);
    assert!(indexed.contains("FOLLOW_PERSON_ANSWER"), "{indexed}");
}

#[test]
fn ordinary_unmatched_cancelled_and_errored_results_are_not_human() {
    let fixture = Fixture::new("negative");
    let answers = Fixture::answer_map(&["NOT_A_PERSON_ANSWER"]);
    fixture.append(&Fixture::call("ordinary", false));
    fixture.append(&Fixture::result("ordinary", &answers, false));
    fixture.append(&Fixture::result("unmatched", &answers, false));
    fixture.append(&Fixture::call("cancelled", true));
    fixture.append(&Fixture::result("cancelled", "{}", false));
    fixture.append(&Fixture::result("cancelled", &answers, false));
    fixture.append(&Fixture::call("errored", true));
    fixture.append(&Fixture::result("errored", &answers, true));
    fixture.append(&Fixture::call("wrong-key", true));
    fixture.append(&Fixture::result(
        "wrong-key",
        "{\"unasked\":{\"answers\":[\"NOT_A_PERSON_ANSWER\"]}}",
        false,
    ));
    fixture.append(&Fixture::call("reused-id", true));
    fixture.append(&Fixture::call("reused-id", false));
    fixture.append(&Fixture::result("reused-id", &answers, false));
    fixture.sync();
    let said = fixture.run(&["said"]);
    assert!(
        said.contains("\"total_messages\":1") && !said.contains("NOT_A_PERSON_ANSWER"),
        "{said}"
    );
    let found = fixture.run(&[
        "search",
        "--query",
        "NOT_A_PERSON_ANSWER",
        "--sender",
        "human",
    ]);
    assert!(found.contains("\"total_candidates\":0"), "{found}");
}

#[test]
fn separate_questions_can_receive_identical_answers_at_the_same_time() {
    let fixture = Fixture::new("same-answer");
    fixture.append(&Fixture::call("ask-1", true));
    fixture.append(&Fixture::result(
        "ask-1",
        &Fixture::answer_map(&["Same answer"]),
        false,
    ));
    fixture.append(&Fixture::call("ask-2", true));
    fixture.sync();
    let cursor = fs::metadata(&fixture.source).unwrap().len().to_string();
    fixture.append(&Fixture::result(
        "ask-2",
        &Fixture::answer_map(&["Same answer"]),
        false,
    ));
    let followed = fixture.run(&[
        "follow",
        "--source",
        fixture.source.to_str().unwrap(),
        "--after-byte",
        &cursor,
        "--seconds",
        "0",
        "--sender",
        "human",
    ]);
    assert!(followed.contains("Same answer"), "{followed}");
    fixture.sync();
    let said = fixture.run(&["said"]);
    assert!(
        said.contains("\"total_messages\":3") && said.contains("\"copies_skipped\":0"),
        "{said}"
    );
    assert!(fixture
        .run(&["resume", "--brief"])
        .contains("\"via\":\"question_reply\""));
}

#[test]
fn replacing_a_log_discards_pending_question_associations() {
    let fixture = Fixture::new("replacement");
    fixture.append(&Fixture::call("ask-1", true));
    fixture.sync();
    let replacement = fixture.source.with_extension("replacement");
    fs::write(
        &replacement,
        format!(
            "{}{}",
            Fixture::INITIAL,
            Fixture::result(
                "ask-1",
                &Fixture::answer_map(&["UNMATCHED_AFTER_REPLACEMENT"]),
                false
            )
        ),
    )
    .unwrap();
    fs::rename(replacement, &fixture.source).unwrap();
    fixture.sync();
    let said = fixture.run(&["said"]);
    assert!(
        said.contains("\"total_messages\":1") && !said.contains("UNMATCHED_AFTER_REPLACEMENT"),
        "{said}"
    );
}

#[test]
fn an_old_corpus_is_automatically_rebuilt_to_include_question_answers() {
    let fixture = Fixture::new("migration");
    fixture.append(&Fixture::call("ask-1", true));
    fixture.append(&Fixture::result(
        "ask-1",
        &Fixture::answer_map(&["ANSWER_AFTER_UPGRADE"]),
        false,
    ));
    fixture.sync();
    let catalog = fixture.corpus.join("sources.tsv");
    let old = fs::read_to_string(&catalog)
        .unwrap()
        .lines()
        .enumerate()
        .map(|(index, line)| {
            if index == 0 {
                line.replace("v=9", "v=7")
            } else {
                line.split('\t').take(20).collect::<Vec<_>>().join("\t")
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
        + "\n";
    fs::write(catalog, old).unwrap();
    let rebuilt = fixture.sync();
    assert!(
        rebuilt.contains("\"rebuild_cause\":\"format_changed\""),
        "{rebuilt}"
    );
    let said = fixture.run(&["said"]);
    assert!(
        said.contains("ANSWER_AFTER_UPGRADE") && said.contains("\"total_messages\":2"),
        "{said}"
    );
    assert!(fixture.sync().contains("\"sources_reused\":1"));
}
