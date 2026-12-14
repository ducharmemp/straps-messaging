use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use josekit::jwe::{self, Dir, JweHeader};
use serde::{Deserialize, Deserializer, Serialize};
use std::fmt;

pub mod document;
pub mod pairing;
pub mod test_support;

pub const MAX_WIRE: usize = 65_536;
pub const MAX_HEADER: usize = 1_024;
pub const MAX_PAYLOAD: usize = 49_152;
pub const MAX_TEXT: usize = 8_192;
pub const MAX_SEQ: u64 = 1 << 20;
pub const MAX_SENT_AT: u64 = (1 << 53) - 1;
pub const ROSTER_SIZE: usize = 40_960;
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

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Payload {
    pub text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reply_to: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thread_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub seq: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sent_at: Option<u64>,
}

#[derive(Deserialize)]
#[serde(remote = "Payload", deny_unknown_fields)]
struct PayloadFields {
    text: String,
    #[serde(default, deserialize_with = "present_string")]
    reply_to: Option<String>,
    #[serde(default, deserialize_with = "present_string")]
    from: Option<String>,
    #[serde(default, deserialize_with = "present_string")]
    thread_id: Option<String>,
    #[serde(default, deserialize_with = "present_u64")]
    seq: Option<u64>,
    #[serde(default, deserialize_with = "present_u64")]
    sent_at: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Roster {
    pub sent_at: u64,
    pub sessions: Vec<RosterSession>,
}

#[derive(Deserialize)]
#[serde(remote = "Roster", deny_unknown_fields)]
struct RosterFields {
    sent_at: u64,
    sessions: Vec<RosterSession>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RosterSession {
    pub thread_id: String,
    pub from: String,
}

#[derive(Deserialize)]
#[serde(remote = "RosterSession", deny_unknown_fields)]
struct RosterSessionFields {
    thread_id: String,
    from: String,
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
object_deserialize!(Payload, PayloadFields);
object_deserialize!(Roster, RosterFields);
object_deserialize!(RosterSession, RosterSessionFields);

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

pub fn valid_from(value: &str) -> bool {
    !value.is_empty() && value.len() <= MAX_TEXT && !value.bytes().any(|b| b.is_ascii_control())
}

impl Payload {
    fn version(&self) -> u64 {
        if self.seq.is_some() || self.sent_at.is_some() {
            4
        } else if self.thread_id.is_some() {
            3
        } else if self.from.is_some() {
            2
        } else {
            1
        }
    }
    pub fn validate(&self) -> Result<()> {
        if self.text.len() <= MAX_TEXT
            && self.reply_to.as_deref().is_none_or(id)
            && self.from.as_deref().is_none_or(valid_from)
            && self.thread_id.as_deref().is_none_or(id)
            && self.seq.is_none_or(|seq| (1..=MAX_SEQ).contains(&seq))
            && self.sent_at.is_none_or(|sent_at| sent_at <= MAX_SENT_AT)
            && self.seq.is_some() == self.sent_at.is_some()
            && self.seq.is_some() == (self.thread_id.is_some() && self.from.is_none())
        {
            Ok(())
        } else {
            Err(Error)
        }
    }
}

impl Header {
    fn new(context: &Context, v: u64) -> Self {
        Self {
            alg: "dir".into(),
            enc: "A256GCM".into(),
            v,
            pair: context.pair.clone(),
            route: context.route.clone(),
            mid: context.mid.clone(),
            direction: context.direction.clone(),
        }
    }

    fn validate(&self, context: &Context) -> Result<()> {
        if self.alg == "dir"
            && self.enc == "A256GCM"
            && (self.v == 1
                || (matches!(self.v, 2 | 3 | 5) && context.direction == "editor-to-app")
                || (self.v == 4 && context.direction == "app-to-editor"))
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

fn inspect(envelope: &str, context: &Context) -> Result<u64> {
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
    header.validate(context)?;
    Ok(header.v)
}

pub fn encode(key: &[u8; 32], context: &Context, payload: &Payload) -> Result<String> {
    context.validate()?;
    payload.validate()?;
    let bytes = serde_json::to_vec(payload).map_err(|_| Error)?;
    seal(key, context, &bytes, payload.version())
}

fn seal(key: &[u8; 32], context: &Context, bytes: &[u8], version: u64) -> Result<String> {
    if bytes.len() > MAX_PAYLOAD {
        return Err(Error);
    }
    let header = Header::new(context, version);
    header.validate(context)?;
    let header = serde_json::to_vec(&header).map_err(|_| Error)?;
    let header = JweHeader::from_bytes(&header).map_err(|_| Error)?;
    let encrypter = Dir.encrypter_from_bytes(key).map_err(|_| Error)?;
    let envelope = jwe::serialize_compact(bytes, &header, &encrypter).map_err(|_| Error)?;
    inspect(&envelope, context)?;
    Ok(envelope)
}

fn open(key: &[u8; 32], context: &Context, envelope: &str) -> Result<(u64, Vec<u8>)> {
    let version = inspect(envelope, context)?;
    let decrypter = Dir.decrypter_from_bytes(key).map_err(|_| Error)?;
    let (bytes, _) = jwe::deserialize_compact(envelope, &decrypter).map_err(|_| Error)?;
    if bytes.len() > MAX_PAYLOAD {
        return Err(Error);
    }
    Ok((version, bytes))
}

pub fn decode(key: &[u8; 32], context: &Context, envelope: &str) -> Result<Payload> {
    let (version, bytes) = open(key, context, envelope)?;
    let payload: Payload = serde_json::from_slice(&bytes).map_err(|_| Error)?;
    if payload.version() != version {
        return Err(Error);
    }
    payload.validate()?;
    Ok(payload)
}

pub fn valid_title(value: &str) -> bool {
    !value.is_empty() && value.len() <= MAX_TITLE && !value.bytes().any(|b| b.is_ascii_control())
}

impl Roster {
    pub fn validate(&self) -> Result<()> {
        let mut seen = std::collections::HashSet::new();
        if self.sent_at <= MAX_SENT_AT
            && self.sessions.len() <= MAX_SESSIONS
            && self.sessions.iter().all(|session| {
                id(&session.thread_id)
                    && valid_title(&session.from)
                    && seen.insert(&session.thread_id)
            })
        {
            Ok(())
        } else {
            Err(Error)
        }
    }
}

pub fn encode_roster(key: &[u8; 32], context: &Context, roster: &Roster) -> Result<String> {
    context.validate()?;
    roster.validate()?;
    let mut bytes = serde_json::to_vec(roster).map_err(|_| Error)?;
    if bytes.len() > ROSTER_SIZE {
        return Err(Error);
    }
    bytes.resize(ROSTER_SIZE, b' ');
    seal(key, context, &bytes, 5)
}

pub fn decode_roster(key: &[u8; 32], context: &Context, envelope: &str) -> Result<Roster> {
    let (version, bytes) = open(key, context, envelope)?;
    if version != 5 || bytes.len() != ROSTER_SIZE {
        return Err(Error);
    }
    let end = bytes.iter().rposition(|&b| b != b' ').ok_or(Error)?;
    if bytes[0] != b'{' || bytes[end] != b'}' {
        return Err(Error);
    }
    let roster: Roster = serde_json::from_slice(&bytes[..=end]).map_err(|_| Error)?;
    roster.validate()?;
    Ok(roster)
}
