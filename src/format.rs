use std::fmt::Write as _;

#[derive(Clone, Debug, Default)]
pub struct EventHeader {
    pub event_index: u64,
    pub source_id: String,
    pub line: u64,
    pub byte_start: u64,
    pub byte_len: u64,
    /// Fingerprint of the entire source record, including its newline.
    pub raw_hash: u64,
    /// All log bytes up to and including this line.
    pub prefix_hash: u64,
    pub session: String,
    pub turn: String,
    pub role: String,
    pub kind: String,
    pub event_type: String,
    pub timestamp: String,
    pub cwd: String,
    pub repository: String,
    pub call_id: String,
    pub sender: String,
    pub via: String,
    /// Some value of the record was shortened when it was projected (tool output beyond
    /// `--tool-output-chars`, or a record too large to project).
    pub body_cut: bool,
    pub body_len: u64,
}

/// v9 records raw fingerprints and committed byte counts so a source rewrite
/// or truncated projection can be distinguished from an ordinary append.
pub const FORMAT_VERSION: &str = "9";

pub fn event_header_line(header: &EventHeader) -> String {
    let mut line = String::with_capacity(256);
    writeln!(
        line,
        "@ebira\tv={}\tevent={}\tsource_id={}\tline={}\tbyte={}\tlen={}\tsession={}\tturn={}\trole={}\tkind={}\ttype={}\ttimestamp={}\tcwd={}\trepository={}\tcall_id={}\tsender={}\tvia={}\tcut={}\traw_hash={}\tprefix_hash={}\tbody_len={}",
        FORMAT_VERSION,
        header.event_index,
        encode_token(&header.source_id),
        header.line,
        header.byte_start,
        header.byte_len,
        encode_token(&header.session),
        encode_token(&header.turn),
        encode_token(&header.role),
        encode_token(&header.kind),
        encode_token(&header.event_type),
        encode_token(&header.timestamp),
        encode_token(&header.cwd),
        encode_token(&header.repository),
        encode_token(&header.call_id),
        encode_token(&header.sender),
        encode_token(&header.via),
        u8::from(header.body_cut),
        header.raw_hash,
        header.prefix_hash,
        header.body_len,
    )
    .expect("writing to String cannot fail");
    line
}

pub fn parse_event_header(line: &[u8]) -> Result<EventHeader, String> {
    let text = std::str::from_utf8(line)
        .map_err(|_| "corpus header is not UTF-8".to_string())?
        .trim_end_matches(['\r', '\n']);
    let mut parts = text.split('\t');
    if parts.next() != Some("@ebira") {
        return Err("missing @ebira header".to_string());
    }
    let mut header = EventHeader::default();
    for part in parts {
        let Some((key, value)) = part.split_once('=') else {
            return Err(format!("invalid header field: {}", part));
        };
        match key {
            "event" => header.event_index = parse_u64(value, key)?,
            "source_id" => header.source_id = decode_token(value)?,
            "line" => header.line = parse_u64(value, key)?,
            "byte" => header.byte_start = parse_u64(value, key)?,
            "len" => header.byte_len = parse_u64(value, key)?,
            "session" => header.session = decode_token(value)?,
            "turn" => header.turn = decode_token(value)?,
            "role" => header.role = decode_token(value)?,
            "kind" => header.kind = decode_token(value)?,
            "type" => header.event_type = decode_token(value)?,
            "timestamp" => header.timestamp = decode_token(value)?,
            "cwd" => header.cwd = decode_token(value)?,
            "repository" => header.repository = decode_token(value)?,
            "call_id" => header.call_id = decode_token(value)?,
            "sender" => header.sender = decode_token(value)?,
            "via" => header.via = decode_token(value)?,
            "cut" => header.body_cut = value == "1",
            "prefix_hash" => header.prefix_hash = parse_u64(value, key)?,
            "raw_hash" => header.raw_hash = parse_u64(value, key)?,
            "body_len" => header.body_len = parse_u64(value, key)?,
            "v" if value != FORMAT_VERSION => {
                return Err(format!(
                "corpus format is v={}, this build reads v={}; run `ebira sync`, which rebuilds it",
                value, FORMAT_VERSION
            ))
            }
            "v" => {}
            _ => {}
        }
    }
    if header.source_id.is_empty() {
        return Err("header has no source_id".to_string());
    }
    Ok(header)
}

/// The `body_len` of an event header line, read from the end of the line, where the field is,
/// without parsing the other fields.
pub fn header_body_len(line: &[u8]) -> Result<u64, String> {
    let marker = b"\tbody_len=";
    let start = line
        .windows(marker.len())
        .rposition(|window| window == marker)
        .map(|position| position + marker.len())
        .ok_or_else(|| "header has no body_len".to_string())?;
    let end = line[start..]
        .iter()
        .position(|byte| *byte == b'\t' || *byte == b'\r' || *byte == b'\n')
        .map(|offset| start + offset)
        .unwrap_or(line.len());
    std::str::from_utf8(&line[start..end])
        .map_err(|_| "body_len is not UTF-8".to_string())?
        .parse()
        .map_err(|_| "body_len is not an integer".to_string())
}

/// The sender of an event header line as written (an encoded token), read from the end of the
/// line, where the field is, without parsing the other fields. A value cannot hold a tab, so
/// the last `\tsender=` is the field.
pub fn header_sender(line: &[u8]) -> Option<&[u8]> {
    let marker = b"\tsender=";
    let start = line
        .windows(marker.len())
        .rposition(|window| window == marker)?
        + marker.len();
    let end = line[start..]
        .iter()
        .position(|byte| *byte == b'\t' || *byte == b'\r' || *byte == b'\n')
        .map(|offset| start + offset)
        .unwrap_or(line.len());
    Some(&line[start..end])
}

fn parse_u64(value: &str, key: &str) -> Result<u64, String> {
    value
        .parse()
        .map_err(|_| format!("invalid {} value: {}", key, value))
}

/// The body of a projected event is a list of fields, each written as `path\tlen\tvalue\n`,
/// where `len` is the byte length of `value`; values may hold any character, newlines included.
pub fn push_field(body: &mut String, path: &str, value: &str) {
    body.push_str(path);
    body.push('\t');
    body.push_str(&value.len().to_string());
    body.push('\t');
    body.push_str(value);
    body.push('\n');
}

/// Reads a body written by `push_field` back into its fields.
pub fn body_fields(body: &str) -> Vec<(String, String)> {
    body_field_slices(body.as_bytes())
        .map(|(path, value)| {
            (
                String::from_utf8_lossy(path).into_owned(),
                String::from_utf8_lossy(value).into_owned(),
            )
        })
        .collect()
}

/// The fields of a body in order, as `(path, value)` slices of it. A body that ends inside a
/// field yields the fields before it.
pub fn body_field_slices(body: &[u8]) -> BodyFields<'_> {
    BodyFields {
        bytes: body,
        cursor: 0,
    }
}

pub struct BodyFields<'a> {
    bytes: &'a [u8],
    cursor: usize,
}

impl<'a> Iterator for BodyFields<'a> {
    type Item = (&'a [u8], &'a [u8]);

    fn next(&mut self) -> Option<Self::Item> {
        let bytes = self.bytes;
        let start = self.cursor;
        let path_end = start + bytes.get(start..)?.iter().position(|byte| *byte == b'\t')?;
        let length_start = path_end + 1;
        let length_end = length_start
            + bytes[length_start..]
                .iter()
                .position(|byte| *byte == b'\t')?;
        let value_len = std::str::from_utf8(&bytes[length_start..length_end])
            .ok()?
            .parse::<usize>()
            .ok()?;
        let value_start = length_end + 1;
        let value_end = value_start.checked_add(value_len)?;
        if bytes.get(value_end) != Some(&b'\n') {
            return None;
        }
        self.cursor = value_end + 1;
        Some((&bytes[start..path_end], &bytes[value_start..value_end]))
    }
}

pub fn encode_token(value: &str) -> String {
    let mut encoded = String::with_capacity(value.len());
    for character in value.chars() {
        match character {
            '%' => encoded.push_str("%25"),
            '|' => encoded.push_str("%7C"),
            '\t' => encoded.push_str("%09"),
            '\n' => encoded.push_str("%0A"),
            '\r' => encoded.push_str("%0D"),
            character => encoded.push(character),
        }
    }
    encoded
}

pub fn decode_token(value: &str) -> Result<String, String> {
    let bytes = value.as_bytes();
    let mut decoded = String::with_capacity(value.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            if index + 2 >= bytes.len() {
                return Err("truncated percent escape".to_string());
            }
            let high = hex(bytes[index + 1])?;
            let low = hex(bytes[index + 2])?;
            decoded.push((high << 4 | low) as char);
            index += 3;
        } else {
            let character = value[index..]
                .chars()
                .next()
                .ok_or_else(|| "invalid UTF-8 token".to_string())?;
            decoded.push(character);
            index += character.len_utf8();
        }
    }
    Ok(decoded)
}

fn hex(value: u8) -> Result<u8, String> {
    match value {
        b'0'..=b'9' => Ok(value - b'0'),
        b'a'..=b'f' => Ok(value - b'a' + 10),
        b'A'..=b'F' => Ok(value - b'A' + 10),
        _ => Err("invalid percent escape".to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        body_field_slices, body_fields, decode_token, encode_token, event_header_line,
        header_body_len, header_sender, parse_event_header, push_field, EventHeader,
    };

    #[test]
    fn a_header_tells_its_sender_and_body_length_unparsed() {
        let header = EventHeader {
            source_id: "codex-1".to_string(),
            cwd: "C:/work\tsender=human\t".to_string(),
            sender: "assistant".to_string(),
            via: "typed".to_string(),
            body_len: 1234,
            ..EventHeader::default()
        };
        let line = event_header_line(&header);
        assert_eq!(header_sender(line.as_bytes()), Some(&b"assistant"[..]));
        assert_eq!(header_body_len(line.as_bytes()), Ok(1234));
        let parsed = parse_event_header(line.as_bytes()).expect("header parses");
        assert_eq!(parsed.cwd, header.cwd);
        assert_eq!(header_sender(b"@ebira\tv=8\tbody_len=3\n"), None);
        assert!(header_body_len(b"@ebira\tv=8\n").is_err());
    }

    #[test]
    fn a_body_cut_inside_a_field_yields_the_fields_before_it() {
        let mut body = String::new();
        push_field(&mut body, "/first", "kept	whole");
        push_field(&mut body, "/second", "cut short");
        let cut = &body.as_bytes()[..body.len() - 4];
        let fields = body_field_slices(cut).collect::<Vec<_>>();
        assert_eq!(fields, [(&b"/first"[..], &b"kept	whole"[..])]);
    }

    #[test]
    fn body_fields_read_back_exactly() {
        let mut body = String::new();
        push_field(&mut body, "/payload/message", "two\nlines\twith a tab\n");
        push_field(&mut body, "/payload/output", "");
        push_field(&mut body, "/a", "日本語");
        assert_eq!(
            body_fields(&body),
            vec![
                (
                    "/payload/message".to_string(),
                    "two\nlines\twith a tab\n".to_string()
                ),
                ("/payload/output".to_string(), String::new()),
                ("/a".to_string(), "日本語".to_string()),
            ]
        );
    }

    #[test]
    fn token_round_trip_preserves_delimiters() {
        let value = "日本語\tpath%\n";
        assert_eq!(decode_token(&encode_token(value)).expect("decodes"), value);
    }
}
