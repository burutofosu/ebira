//! Correlate native question tools with their structured answers. Tool output text alone
//! is never evidence that a person answered a question.

use crate::core::{EventKind, Projection, RecordMeta, Sender, SourceOrigin};
use crate::format::{decode_token, encode_token, push_field};
use crate::jsonl::{parse_record, Field, ScalarKind};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Debug, Default)]
pub struct QuestionTracker {
    pending: BTreeMap<String, Vec<String>>,
}

impl QuestionTracker {
    /// A compact, escaped checkpoint, itself escaped as one source-catalog column.
    pub fn encode(&self) -> String {
        self.pending
            .iter()
            .map(|(id, keys)| {
                let mut fields = vec!["codex".to_string(), encode_token(id)];
                fields.extend(keys.iter().map(|key| encode_token(key)));
                fields.join("\t")
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    pub fn decode(value: &str) -> Result<Self, String> {
        let mut state = Self::default();
        if value.is_empty() {
            return Ok(state);
        }
        for line in value.split('\n') {
            let fields = line.split('\t').collect::<Vec<_>>();
            if fields.len() < 3 {
                return Err("question checkpoint has fewer than three fields".into());
            }
            if fields[0] != "codex" {
                return Err("question checkpoint has an unknown tool kind".into());
            }
            let id = decode_token(fields[1])?;
            let keys = fields[2..]
                .iter()
                .map(|key| decode_token(key))
                .collect::<Result<Vec<_>, _>>()?;
            if id.is_empty()
                || keys.iter().any(String::is_empty)
                || keys.iter().collect::<BTreeSet<_>>().len() != keys.len()
                || state.pending.contains_key(&id)
            {
                return Err("question checkpoint has empty or duplicate identifiers".into());
            }
            state.pending.insert(id, keys);
        }
        Ok(state)
    }

    pub fn project(
        &mut self,
        origin: SourceOrigin,
        fields: &[Field],
        meta: &mut RecordMeta,
    ) -> Option<Projection> {
        if origin == SourceOrigin::Generic || text(fields, "/type") != Some("response_item") {
            return None;
        }
        let id = text(fields, "/payload/call_id")?;
        let body = match text(fields, "/payload/type") {
            Some("function_call" | "custom_tool_call") => {
                self.pending.remove(id);
                if matches!(
                    text(fields, "/payload/name"),
                    Some("request_user_input" | "functions.request_user_input")
                ) {
                    if let Some(arguments) = text(fields, "/payload/arguments")
                        .or_else(|| text(fields, "/payload/input"))
                    {
                        if let Ok(arguments) = parse_record(arguments.as_bytes(), 0) {
                            let keys = keys(&arguments, "/questions", "id");
                            if !id.is_empty() && !keys.is_empty() {
                                self.pending.insert(id.to_string(), keys);
                            }
                        }
                    }
                }
                return None;
            }
            Some("function_call_output" | "custom_tool_call_output") => {
                if !self.pending.contains_key(id) {
                    return None;
                }
                let response = text(fields, "/payload/output")
                    .and_then(|value| parse_record(value.as_bytes(), 0).ok());
                // An acknowledgement is not an answer; leave a pending request intact.
                if !flag(fields, "/payload/is_error")
                    && response.as_ref().is_some_and(|data| {
                        flag(data, "/accepted")
                            && !data.iter().any(|field| field.path.starts_with("/answers/"))
                    })
                {
                    return None;
                }
                let keys = self.pending.remove(id)?;
                if flag(fields, "/payload/is_error") {
                    return None;
                }
                answer_body(&response?, &keys)
            }
            _ => return None,
        };
        if body.is_empty() {
            return None;
        }
        meta.sender = Sender::Human;
        meta.via = "question_reply".to_string();
        meta.event_kind = EventKind::User;
        meta.role = Some("user".to_string());
        meta.call_id = Some(id.to_string());
        Some(Projection { body, cut: false })
    }
}

fn text<'a>(fields: &'a [Field], path: &str) -> Option<&'a str> {
    fields
        .iter()
        .find(|field| field.path == path && field.kind == ScalarKind::String)
        .map(|field| field.value.as_str())
}

fn flag(fields: &[Field], path: &str) -> bool {
    fields
        .iter()
        .any(|field| field.path == path && field.kind == ScalarKind::Bool && field.value == "true")
}

fn indices(fields: &[Field], array: &str) -> BTreeSet<usize> {
    let prefix = format!("{array}/");
    fields
        .iter()
        .filter_map(|field| {
            field
                .path
                .strip_prefix(&prefix)?
                .split('/')
                .next()?
                .parse()
                .ok()
        })
        .collect()
}

fn keys(fields: &[Field], array: &str, key: &str) -> Vec<String> {
    let mut result = Vec::new();
    for index in indices(fields, array) {
        if let Some(value) = text(fields, &format!("{array}/{index}/{key}")) {
            if !value.is_empty() && !result.iter().any(|known| known == value) {
                result.push(value.to_string());
            }
        }
    }
    result
}

fn pointer(value: &str) -> String {
    value.replace('~', "~0").replace('/', "~1")
}

fn answer_body(fields: &[Field], keys: &[String]) -> String {
    let mut body = String::new();
    let answers = keys
        .iter()
        .map(|key| {
            let root = format!("/answers/{}/answers", pointer(key));
            indices(fields, &root)
                .into_iter()
                .filter_map(|index| text(fields, &format!("{root}/{index}")))
                .filter(|value| !value.trim().is_empty())
                .collect::<Vec<_>>()
        })
        .filter(|values| !values.is_empty());
    // Synthetic numeric paths keep question wording out of the person's searchable text,
    // and cannot contain tabs or newlines from question identifiers.
    for (question_index, values) in answers.into_iter().enumerate() {
        for (index, value) in values.into_iter().enumerate() {
            push_field(
                &mut body,
                &format!("/answers/0/{question_index}/{index}"),
                value,
            );
        }
    }
    body
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::{classify_sender, human_text_from_body, record_meta};

    fn read(
        tracker: &mut QuestionTracker,
        origin: SourceOrigin,
        record: &str,
    ) -> Option<(String, RecordMeta)> {
        let fields = parse_record(record.as_bytes(), 0).unwrap();
        let mut meta = record_meta(&fields);
        classify_sender(origin, &fields, &mut meta);
        tracker
            .project(origin, &fields, &mut meta)
            .map(|projection| {
                assert!(!projection.cut);
                assert_eq!(meta.sender, Sender::Human);
                assert_eq!(meta.via, "question_reply");
                assert_eq!(meta.event_kind, EventKind::User);
                (human_text_from_body(&projection.body).0, meta)
            })
    }

    #[test]
    fn codex_projects_multiple_answers_in_question_order_for_native_call_encodings() {
        for name in ["request_user_input", "functions.request_user_input"] {
            for (call_type, arguments_field, output_type) in [
                ("function_call", "arguments", "function_call_output"),
                ("custom_tool_call", "input", "custom_tool_call_output"),
            ] {
                let mut tracker = QuestionTracker::default();
                let call = format!(
                    r#"{{"type":"response_item","payload":{{"type":"{call_type}","name":"{name}","call_id":"ask","{arguments_field}":"{{\"questions\":[{{\"id\":\"second\",\"question\":\"AGENT_QUESTION\"}},{{\"id\":\"first\",\"question\":\"AGENT_QUESTION\"}}]}}"}}}}"#
                );
                assert!(read(&mut tracker, SourceOrigin::CodexThread, &call).is_none());
                let answer = format!(
                    r#"{{"type":"response_item","payload":{{"type":"{output_type}","call_id":"ask","output":"{{\"answers\":{{\"first\":{{\"answers\":[\"One\",\"Two\"]}},\"second\":{{\"answers\":[\"Three\"]}},\"unasked\":{{\"answers\":[\"IGNORE\"]}}}}}}"}}}}"#
                );
                let (text, meta) = read(&mut tracker, SourceOrigin::CodexThread, &answer).unwrap();
                assert_eq!(text, "Three\nOne\nTwo");
                assert_eq!(meta.call_id.as_deref(), Some("ask"));
                assert!(read(&mut tracker, SourceOrigin::CodexThread, &answer).is_none());
            }
        }
    }

    #[test]
    fn an_acknowledgement_waits_for_an_answer_but_an_error_consumes_the_request() {
        const CALL: &str = r#"{"type":"response_item","payload":{"type":"function_call","name":"request_user_input","call_id":"ask","arguments":"{\"questions\":[{\"id\":\"q\"}]}"}}"#;
        const ACK: &str = r#"{"type":"response_item","payload":{"type":"function_call_output","call_id":"ask","output":"{\"accepted\":true}"}}"#;
        const ANSWER: &str = r#"{"type":"response_item","payload":{"type":"function_call_output","call_id":"ask","output":"{\"answers\":{\"q\":{\"answers\":[\"Yes\"]}}}"}}"#;
        let mut tracker = QuestionTracker::default();
        read(&mut tracker, SourceOrigin::CodexThread, CALL);
        assert!(read(&mut tracker, SourceOrigin::CodexThread, ACK).is_none());
        tracker = QuestionTracker::decode(&tracker.encode()).unwrap();
        assert_eq!(
            read(&mut tracker, SourceOrigin::CodexThread, ANSWER)
                .unwrap()
                .0,
            "Yes"
        );

        read(&mut tracker, SourceOrigin::CodexThread, CALL);
        let error = ACK.replace("\"output\":", "\"is_error\":true,\"output\":");
        assert!(read(&mut tracker, SourceOrigin::CodexThread, &error).is_none());
        assert!(read(&mut tracker, SourceOrigin::CodexThread, ANSWER).is_none());
    }

    #[test]
    fn corrupt_question_checkpoints_are_rejected() {
        for bad in [
            "codex\task",
            "other\task\tq",
            "codex\t\tq",
            "codex\task\t",
            "codex\task\tq\tq",
            "codex\task\tq\ncodex\task\tr",
            "codex\task\t%GG",
        ] {
            assert!(QuestionTracker::decode(bad).is_err(), "{bad}");
        }
    }
}
