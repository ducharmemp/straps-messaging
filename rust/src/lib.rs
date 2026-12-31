use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use josekit::jwe::{self, Dir, JweHeader};
use serde::{Deserialize, Deserializer, Serialize};
use std::fmt;

pub mod document;
pub mod pairing;
pub mod test_support;

pub const MAX_WIRE: usize = 65_536;
pub const MAX_HEADER: usize = 1_024;
pub const MAX_PAYLOAD: usize = 40_960;
pub const MAX_TEXT: usize = 8_192;
pub const VERSION: u64 = 6;
pub const SECTION_SIZES: [usize; 4] = [1_024, 4_096, 16_384, 40_960];
pub const MAX_PARTS: u64 = 16;
pub const MAX_STREAM: usize = 524_288;
pub const MAX_TYPE: usize = 64;
pub const MAX_OPEN: usize = 16;
pub const MAX_SEQ: u64 = 1 << 20;
pub const MAX_SENT_AT: u64 = (1 << 53) - 1;
pub const MAX_INDEX: u64 = (1 << 53) - 1;
pub const MAX_SESSIONS: usize = 64;
pub const MAX_TITLE: usize = 256;

#[derive(Debug)]
pub struct Error;

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("invalid message")
    }
}

impl std::error::Error for Error {}

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Context {
    pub pair: String,
    pub route: String,
    pub mid: String,
    pub direction: String,
}

#[derive(Deserialize)]
#[serde(remote = "Context", deny_unknown_fields)]
struct ContextFields {
    pair: String,
    route: String,
    mid: String,
    direction: String,
}

macro_rules! object_deserialize {
    ($target:ty, $fields:ident) => {
        impl<'de> Deserialize<'de> for $target {
            fn deserialize<D: Deserializer<'de>>(de: D) -> std::result::Result<Self, D::Error> {
                struct ObjectVisitor;
                impl<'de> serde::de::Visitor<'de> for ObjectVisitor {
                    type Value = $target;
                    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                        f.write_str("a JSON object")
                    }
                    fn visit_map<M: serde::de::MapAccess<'de>>(
                        self,
                        map: M,
                    ) -> std::result::Result<Self::Value, M::Error> {
                        $fields::deserialize(serde::de::value::MapAccessDeserializer::new(map))
                    }
                }
                de.deserialize_map(ObjectVisitor)
            }
        }
    };
}

object_deserialize!(Context, ContextFields);

pub fn present_string<'de, D: Deserializer<'de>>(
    de: D,
) -> std::result::Result<Option<String>, D::Error> {
    String::deserialize(de).map(Some)
}

pub fn present_u64<'de, D: Deserializer<'de>>(de: D) -> std::result::Result<Option<u64>, D::Error> {
    u64::deserialize(de).map(Some)
}

#[derive(Serialize)]
struct Header {
    alg: String,
    enc: String,
    v: u64,
    pair: String,
    route: String,
    mid: String,
    direction: String,
}

#[derive(Deserialize)]
#[serde(remote = "Header", deny_unknown_fields)]
struct HeaderFields {
    alg: String,
    enc: String,
    v: u64,
    pair: String,
    route: String,
    mid: String,
    direction: String,
}

object_deserialize!(Header, HeaderFields);

fn id(value: &str) -> bool {
    value.len() == 32
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

impl Context {
    pub fn validate(&self) -> Result<()> {
        if id(&self.pair)
            && id(&self.route)
            && id(&self.mid)
            && matches!(self.direction.as_str(), "editor-to-app" | "app-to-editor")
        {
            Ok(())
        } else {
            Err(Error)
        }
    }
}

impl Header {
    fn new(context: &Context) -> Self {
        Self {
            alg: "dir".into(),
            enc: "A256GCM".into(),
            v: VERSION,
            pair: context.pair.clone(),
            route: context.route.clone(),
            mid: context.mid.clone(),
            direction: context.direction.clone(),
        }
    }

    fn validate(&self, context: &Context) -> Result<()> {
        if self.alg == "dir"
            && self.enc == "A256GCM"
            && self.v == VERSION
            && self.pair == context.pair
            && self.route == context.route
            && self.mid == context.mid
            && self.direction == context.direction
        {
            Ok(())
        } else {
            Err(Error)
        }
    }
}

pub fn key_from_hex(value: &str) -> Result<[u8; 32]> {
    if value.len() != 64 || !value.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(Error);
    }
    let mut key = [0; 32];
    for (i, byte) in key.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&value[i * 2..i * 2 + 2], 16).map_err(|_| Error)?;
    }
    Ok(key)
}

fn segment(value: &str) -> Result<Vec<u8>> {
    let decoded = URL_SAFE_NO_PAD.decode(value).map_err(|_| Error)?;
    if URL_SAFE_NO_PAD.encode(&decoded) != value {
        return Err(Error);
    }
    Ok(decoded)
}

fn inspect(envelope: &str, context: &Context) -> Result<()> {
    context.validate()?;
    if envelope.len() > MAX_WIRE {
        return Err(Error);
    }
    let parts: Vec<_> = envelope.split('.').collect();
    if parts.len() != 5 || !parts[1].is_empty() {
        return Err(Error);
    }
    let header = segment(parts[0])?;
    if header.len() > MAX_HEADER
        || segment(parts[2])?.len() != 12
        || segment(parts[3])?.len() > MAX_PAYLOAD
        || segment(parts[4])?.len() != 16
    {
        return Err(Error);
    }
    let header: Header = serde_json::from_slice(&header).map_err(|_| Error)?;
    header.validate(context)
}

fn seal(key: &[u8; 32], context: &Context, bytes: &[u8]) -> Result<String> {
    context.validate()?;
    if bytes.len() > MAX_PAYLOAD {
        return Err(Error);
    }
    let header = Header::new(context);
    header.validate(context)?;
    let header = serde_json::to_vec(&header).map_err(|_| Error)?;
    let header = JweHeader::from_bytes(&header).map_err(|_| Error)?;
    let encrypter = Dir.encrypter_from_bytes(key).map_err(|_| Error)?;
    let envelope = jwe::serialize_compact(bytes, &header, &encrypter).map_err(|_| Error)?;
    inspect(&envelope, context)?;
    Ok(envelope)
}

fn open(key: &[u8; 32], context: &Context, envelope: &str) -> Result<Vec<u8>> {
    inspect(envelope, context)?;
    let decrypter = Dir.decrypter_from_bytes(key).map_err(|_| Error)?;
    let (bytes, _) = jwe::deserialize_compact(envelope, &decrypter).map_err(|_| Error)?;
    if bytes.len() > MAX_PAYLOAD {
        return Err(Error);
    }
    Ok(bytes)
}

pub fn valid_title(value: &str) -> bool {
    !value.is_empty() && value.len() <= MAX_TITLE && !value.bytes().any(|b| b.is_ascii_control())
}

pub fn valid_type(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= MAX_TYPE
        && value.bytes().all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-')
        })
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Chunk {
    pub seq: u64,
    pub sent_at: u64,
    pub stream: String,
    pub part: u64,
    pub total: u64,
    pub data: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ChunkWire {
    k: String,
    seq: u64,
    sent_at: u64,
    stream: String,
    part: u64,
    total: u64,
    data: String,
}

impl Chunk {
    pub fn validate(&self) -> Result<()> {
        if (1..=MAX_SEQ).contains(&self.seq)
            && self.sent_at <= MAX_SENT_AT
            && id(&self.stream)
            && (1..=MAX_PARTS).contains(&self.total)
            && (1..=self.total).contains(&self.part)
            && self.data.len() <= MAX_STREAM
        {
            Ok(())
        } else {
            Err(Error)
        }
    }

    fn wire(&self) -> ChunkWire {
        ChunkWire {
            k: "chunk".into(),
            seq: self.seq,
            sent_at: self.sent_at,
            stream: self.stream.clone(),
            part: self.part,
            total: self.total,
            data: self.data.clone(),
        }
    }
}

pub fn encode_chunk(key: &[u8; 32], context: &Context, chunk: &Chunk) -> Result<String> {
    chunk.validate()?;
    let bytes = serde_json::to_vec(&chunk.wire()).map_err(|_| Error)?;
    seal(key, context, &bytes)
}

pub fn decode_chunk(key: &[u8; 32], context: &Context, envelope: &str) -> Result<Chunk> {
    let bytes = open(key, context, envelope)?;
    let wire: ChunkWire = serde_json::from_slice(&bytes).map_err(|_| Error)?;
    if wire.k != "chunk" {
        return Err(Error);
    }
    let chunk = Chunk {
        seq: wire.seq,
        sent_at: wire.sent_at,
        stream: wire.stream,
        part: wire.part,
        total: wire.total,
        data: wire.data,
    };
    chunk.validate()?;
    Ok(chunk)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Section {
    pub name: String,
    pub sent_at: u64,
    pub body: serde_json::Map<String, serde_json::Value>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SectionWire {
    k: String,
    name: String,
    sent_at: u64,
    body: serde_json::Map<String, serde_json::Value>,
}

impl Section {
    pub fn validate(&self) -> Result<()> {
        if valid_type(&self.name) && self.sent_at <= MAX_SENT_AT {
            Ok(())
        } else {
            Err(Error)
        }
    }
}

pub fn section_size(length: usize) -> Result<usize> {
    SECTION_SIZES
        .into_iter()
        .find(|size| length <= *size)
        .ok_or(Error)
}

fn section_bytes(section: &Section) -> Result<Vec<u8>> {
    section.validate()?;
    serde_json::to_vec(&SectionWire {
        k: "section".into(),
        name: section.name.clone(),
        sent_at: section.sent_at,
        body: section.body.clone(),
    })
    .map_err(|_| Error)
}

pub fn section_len(section: &Section) -> Result<usize> {
    section_bytes(section).map(|bytes| bytes.len())
}

pub fn encode_section(key: &[u8; 32], context: &Context, section: &Section) -> Result<String> {
    if context.direction != "editor-to-app" {
        return Err(Error);
    }
    let mut bytes = section_bytes(section)?;
    bytes.resize(section_size(bytes.len())?, b' ');
    seal(key, context, &bytes)
}

pub fn decode_section(key: &[u8; 32], context: &Context, envelope: &str) -> Result<Section> {
    if context.direction != "editor-to-app" {
        return Err(Error);
    }
    let bytes = open(key, context, envelope)?;
    if !SECTION_SIZES.contains(&bytes.len()) {
        return Err(Error);
    }
    let end = bytes.iter().rposition(|&b| b != b' ').ok_or(Error)?;
    if bytes[0] != b'{' || bytes[end] != b'}' {
        return Err(Error);
    }
    let wire: SectionWire = serde_json::from_slice(&bytes[..=end]).map_err(|_| Error)?;
    if wire.k != "section" {
        return Err(Error);
    }
    let section = Section {
        name: wire.name,
        sent_at: wire.sent_at,
        body: wire.body,
    };
    section.validate()?;
    Ok(section)
}

type Object = serde_json::Map<String, serde_json::Value>;

fn members(object: &Object, required: &[&str], optional: &[&str]) -> bool {
    required.iter().all(|name| object.contains_key(*name))
        && object
            .keys()
            .all(|name| required.contains(&name.as_str()) || optional.contains(&name.as_str()))
}

fn text<'a>(object: &'a Object, name: &str) -> Option<&'a str> {
    object.get(name).and_then(serde_json::Value::as_str)
}

fn hex(object: &Object, name: &str) -> bool {
    text(object, name).is_some_and(id)
}

fn strict(kind: &str, record: &Object, body: &Object) -> bool {
    if !members(record, &["type", "id", "thread", "at", "body"], &[]) {
        return false;
    }
    match kind {
        "session.prompt" => {
            let choices = body.get("choices").and_then(serde_json::Value::as_array);
            let free = body.get("free").and_then(serde_json::Value::as_bool);
            members(body, &["request", "kind", "text", "choices", "free"], &[])
                && hex(body, "request")
                && matches!(text(body, "kind"), Some("permission" | "question"))
                && text(body, "text").is_some_and(|value| {
                    value
                        .chars()
                        .any(|c| !matches!(c, ' ' | '\t' | '\n' | '\r'))
                })
                && choices.is_some_and(|choices| choices.iter().all(serde_json::Value::is_string))
                && (free == Some(true)
                    || (free == Some(false) && choices.is_some_and(|choices| !choices.is_empty())))
        }
        "session.closed" => {
            members(body, &["request", "text"], &[])
                && hex(body, "request")
                && text(body, "text").is_some()
        }
        _ => {
            let index = body.get("index").and_then(serde_json::Value::as_u64);
            let answer = text(body, "text");
            hex(body, "request")
                && ((members(body, &["request", "index"], &[])
                    && index.is_some_and(|index| (1..=MAX_INDEX).contains(&index)))
                    || (members(body, &["request", "text"], &[])
                        && answer.is_some_and(|value| value.len() <= MAX_TEXT)))
        }
    }
}

pub fn valid_record(value: &serde_json::Value) -> bool {
    let Some(record) = value.as_object() else {
        return false;
    };
    let Some(kind) = text(record, "type").filter(|kind| valid_type(kind)) else {
        return false;
    };
    let Some(body) = record.get("body").and_then(serde_json::Value::as_object) else {
        return false;
    };
    let thread = match record.get("thread") {
        Some(value) => value.as_str().is_some_and(id),
        None => !kind.starts_with("session."),
    };
    hex(record, "id")
        && thread
        && record
            .get("at")
            .and_then(serde_json::Value::as_u64)
            .is_some_and(|at| at <= MAX_SENT_AT)
        && (!matches!(kind, "session.prompt" | "session.closed" | "session.answer")
            || strict(kind, record, body))
}

fn bounded(body: &Object) -> bool {
    text(body, "text").is_some_and(|value| value.len() <= MAX_TEXT)
}

fn optional(body: &Object, name: &str, valid: impl Fn(&str) -> bool) -> bool {
    body.get(name)
        .is_none_or(|value| value.as_str().is_some_and(&valid))
}

pub fn valid_body(value: &serde_json::Value) -> bool {
    if !valid_record(value) {
        return false;
    }
    let Some(body) = value.get("body").and_then(serde_json::Value::as_object) else {
        return false;
    };
    let thread = value.get("thread").and_then(serde_json::Value::as_str);
    match value.get("type").and_then(serde_json::Value::as_str) {
        Some("session.info") => {
            text(body, "title").is_some_and(valid_title)
                && optional(body, "parent", |parent| {
                    id(parent) && Some(parent) != thread
                })
        }
        Some("session.message") => {
            matches!(text(body, "role"), Some("user" | "assistant" | "agent"))
                && text(body, "text").is_some()
        }
        Some("note") => {
            text(body, "text").is_some()
                && optional(body, "title", valid_title)
                && optional(body, "reply", id)
        }
        Some("session.send") => bounded(body) && optional(body, "reply", id),
        Some("note.reply") => bounded(body) && hex(body, "reply"),
        _ => true,
    }
}

pub fn records(data: &str) -> Result<Vec<serde_json::Value>> {
    if data.len() > MAX_STREAM {
        return Err(Error);
    }
    let values: Vec<serde_json::Value> = serde_json::from_str(data).map_err(|_| Error)?;
    Ok(values.into_iter().filter(valid_record).collect())
}

fn escaped(character: char) -> usize {
    match character {
        '"' | '\\' | '\n' | '\r' | '\t' | '\u{8}' | '\u{c}' => 2,
        character if (character as u32) < 0x20 => 6,
        character => character.len_utf8(),
    }
}

fn escaped_len(value: &str) -> usize {
    value.chars().map(escaped).sum()
}

pub fn data_budget() -> usize {
    let empty = Chunk {
        seq: MAX_SEQ,
        sent_at: MAX_SENT_AT,
        stream: "0".repeat(32),
        part: MAX_PARTS,
        total: MAX_PARTS,
        data: String::new(),
    };
    MAX_PAYLOAD - serde_json::to_vec(&empty.wire()).map_or(MAX_PAYLOAD, |bytes| bytes.len())
}

pub fn pack(records: &[serde_json::Value]) -> Result<Vec<Vec<String>>> {
    let budget = data_budget();
    let mut streams = Vec::new();
    let mut current: Vec<String> = Vec::new();
    let mut size = 2;
    let flush = |current: &mut Vec<String>, streams: &mut Vec<Vec<String>>| {
        if !current.is_empty() {
            streams.push(vec![format!("[{}]", current.join(","))]);
            current.clear();
        }
    };
    for record in records {
        if !valid_record(record) {
            return Err(Error);
        }
        let json = serde_json::to_string(record).map_err(|_| Error)?;
        let cost = escaped_len(&json);
        if cost + 2 > budget {
            flush(&mut current, &mut streams);
            size = 2;
            let whole = format!("[{json}]");
            if whole.len() > MAX_STREAM {
                return Err(Error);
            }
            let mut parts = vec![String::new()];
            let mut used = 0;
            for character in whole.chars() {
                if used + escaped(character) > budget {
                    parts.push(String::new());
                    used = 0;
                }
                used += escaped(character);
                parts.last_mut().ok_or(Error)?.push(character);
            }
            if parts.len() as u64 > MAX_PARTS {
                return Err(Error);
            }
            streams.push(parts);
            continue;
        }
        if size + cost + usize::from(!current.is_empty()) > budget {
            flush(&mut current, &mut streams);
            size = 2;
        }
        size += cost + usize::from(!current.is_empty());
        current.push(json);
    }
    flush(&mut current, &mut streams);
    Ok(streams)
}
