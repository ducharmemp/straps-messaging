#[cfg(test)]
mod cli_tests;
mod live;

use fs2::FileExt;
use openssl::sha::sha256;
use reqwest::blocking::Client;
use serde::{Deserialize, Deserializer, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    env,
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    net::SocketAddr,
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use straps_message_client::{
    Chunk, MAX_OPEN, MAX_PARTS, MAX_PAYLOAD, MAX_SENT_AT, MAX_SEQ, MAX_SESSIONS, MAX_STREAM,
    MAX_TITLE, MAX_WIRE, Section, VERSION, decode_chunk,
    document::{
        Fallible as Result, Pairing, approval_check, hex, http_client, origin, provision_pair,
        random, valid_hex, valid_label,
    },
    encode_chunk, encode_section, key_from_hex, pack,
    pairing::{
        EditorRun, EditorSecrets, HttpSlots, SAS_MODULUS, SlotTransport, Timing, editor_session,
    },
    records, section_len, valid_body, valid_record, valid_title, valid_type,
};

const LIMIT: u64 = MAX_SEQ;
const RECORD_LIMIT: usize = 4096;
const INBOX_PAGE_SIZE: usize = 16;
const STATE_LIMIT: u64 = 128 * 1024 * 1024;
const INBOX_BUDGET: usize = (STATE_LIMIT / 2) as usize;
const MAX_INSTANCES: usize = 16;
const MAX_INPUT_RECORDS: usize = 64;
const MAX_BATCH: usize = 32;
const MAX_BATCHES: usize = 8;
const FRAME_HEADER: usize = 68;
const MAX_BATCH_BODY: usize = (1 << 20) + MAX_BATCH * FRAME_HEADER;
const SLOTS: u64 = 16;
const MAX_SECTION_BODY: usize = 2048;
const MAX_CWD: usize = 256;
const MAX_HOST: usize = 255;
const MIN_TITLE: usize = 4;
const CLOCK_WINDOW_MS: u64 = 24 * 60 * 60 * 1000;
const HOLD_MS: u64 = 5 * 1000;
const MACHINE_TOUCH_MS: u64 = 60 * 1000;
const TOUCH_MS: u64 = 30 * 60 * 1000;
const SLOT_EXPIRY_MS: u64 = 7 * 24 * 60 * 60 * 1000;
const REFRESH_MS: u64 = 6 * 24 * 60 * 60 * 1000;
const MAX_INPUT: usize = 1024 * 1024;
const UNSUPPORTED_MS: u64 = 60 * 60 * 1000;
const SLOT_RETRY_FIRST_MS: u64 = 30 * 1000;
const SLOT_RETRY_MAX_MS: u64 = 15 * 60 * 1000;
const QUEUE_RETRY_MS: u64 = 5 * 1000;
const PENDING_ROOM: usize = MAX_WIRE + 64;
const MAX_SENT_AT_NAMES: usize = 64;
const BACKOFF_QUEUED: &str = "queue backoff is active; retry submits the pending list now, and send or sync submits it after the backoff";
const TO_APP: [&str; 5] = [
    "session.info",
    "session.message",
    "session.prompt",
    "session.closed",
    "note",
];
const TO_EDITOR: [&str; 3] = ["session.send", "session.answer", "note.reply"];
const STATUSES: [&str; 4] = ["working", "blocked", "idle", "unknown"];

type Object = serde_json::Map<String, serde_json::Value>;

#[derive(Debug)]
struct Rejected(String);

impl std::fmt::Display for Rejected {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Rejected {}

fn rejected(message: impl Into<String>) -> Box<dyn std::error::Error> {
    Box::new(Rejected(message.into()))
}

fn exit_status(error: &(dyn std::error::Error + 'static)) -> i32 {
    if error.is::<Rejected>() { 2 } else { 1 }
}

fn present<'de, D: Deserializer<'de>, T: Deserialize<'de>>(
    de: D,
) -> std::result::Result<Option<T>, D::Error> {
    T::deserialize(de).map(Some)
}

fn is_zero(value: &u64) -> bool {
    *value == 0
}

fn cut(value: &str, limit: usize) -> &str {
    let mut end = limit.min(value.len());
    while !value.is_char_boundary(end) {
        end -= 1;
    }
    &value[..end]
}

fn object(value: serde_json::Value) -> Object {
    match value {
        serde_json::Value::Object(map) => map,
        _ => Object::new(),
    }
}

fn record_id(record: &serde_json::Value) -> &str {
    record["id"].as_str().unwrap_or_default()
}

fn record_type(record: &serde_json::Value) -> &str {
    record["type"].as_str().unwrap_or_default()
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Pending {
    id: String,
    envelope: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum DeliveryState {
    New,
    Delivered,
    Answered,
    Reported,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Delivery {
    sent_at: u64,
    state: DeliveryState,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Session {
    thread: String,
    title: String,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    parent: Option<String>,
    status: String,
    as_of: u64,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    open: Option<Vec<String>>,
}

impl Session {
    fn validate(&self) -> Result<()> {
        if !valid_hex(&self.thread, 32) {
            return Err("session thread must be 32 lowercase hexadecimal characters".into());
        }
        if !valid_title(&self.title) {
            return Err("session title must be 1 to 256 bytes without control characters".into());
        }
        if self
            .parent
            .as_ref()
            .is_some_and(|parent| !valid_hex(parent, 32) || *parent == self.thread)
        {
            return Err("session parent must be another thread ID".into());
        }
        if !STATUSES.contains(&self.status.as_str()) {
            return Err("session status must be working, blocked, idle or unknown".into());
        }
        if self.as_of > MAX_SENT_AT {
            return Err("session as_of is out of range".into());
        }
        if self.open.as_ref().is_some_and(|open| {
            open.len() > MAX_OPEN || !open.iter().all(|request| valid_hex(request, 32))
        }) {
            return Err(format!("session open holds at most {MAX_OPEN} request IDs").into());
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Instance {
    id: String,
    pid: i32,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    start: Option<u64>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    mirror: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    cwd: String,
    sessions: Vec<Session>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    sections: BTreeMap<String, Object>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Partial {
    stream: String,
    total: u64,
    parts: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Slot {
    n: u64,
    digest: String,
    id: String,
    envelope: String,
    encrypted_ms: u64,
    written_ms: u64,
    #[serde(default)]
    sent_at: u64,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct State {
    version: u64,
    pairing: Pairing,
    reservations: u64,
    pending: Vec<Pending>,
    inbox: Vec<serde_json::Value>,
    #[serde(default, skip_serializing_if = "is_zero")]
    seq: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    batch: Vec<String>,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    partial: Option<Partial>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    deliveries: BTreeMap<String, Delivery>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    instances: Vec<Instance>,
    #[serde(default, skip_serializing_if = "is_zero")]
    stale_seq: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pruned_new: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    dropped: u64,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    slots: BTreeMap<String, Slot>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    section_sent_at: BTreeMap<String, u64>,
    #[serde(default, skip_serializing_if = "is_zero")]
    slots_unsupported_ms: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    slots_failures: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    slots_retry_ms: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    queue_retry_ms: u64,
}

#[derive(Deserialize)]
struct Versioned {
    #[serde(default, deserialize_with = "present")]
    version: Option<u64>,
}

#[derive(Deserialize)]
struct V5Message {
    id: String,
    text: String,
    #[serde(default)]
    reply_to: Option<String>,
    #[serde(default)]
    from: Option<String>,
    #[serde(default)]
    thread_id: Option<String>,
}

#[derive(Deserialize)]
struct V5State {
    pairing: Pairing,
    reservations: u64,
    inbox: Vec<V5Message>,
    #[serde(default)]
    app_seq: u64,
    #[serde(default)]
    deliveries: BTreeMap<String, Delivery>,
    #[serde(default)]
    stale_seq: u64,
    #[serde(default)]
    pruned_new: u64,
}

fn handed_over(state: &State, record: &serde_json::Value) -> bool {
    state.pairing.role == "editor" && TO_EDITOR.contains(&record_type(record)) && valid_body(record)
}

fn migrate(old: V5State) -> State {
    let mut state = State::new(old.pairing);
    state.reservations = old.reservations;
    state.seq = old.app_seq;
    state.stale_seq = old.stale_seq;
    state.pruned_new = old.pruned_new;
    for message in old.inbox {
        let delivery = old.deliveries.get(&message.id);
        let mut body = serde_json::json!({"text": message.text});
        if let Some(reply) = &message.reply_to {
            body["reply"] = reply.clone().into();
        }
        let record = match (&message.thread_id, &message.from, &message.reply_to) {
            (Some(_), None, _) if message.text.starts_with("STRAPS-ANSWER/1 ") => continue,
            (Some(thread), None, _) => serde_json::json!({
                "type": "session.send",
                "id": message.id,
                "thread": thread,
                "at": delivery.map_or(0, |delivery| delivery.sent_at),
                "body": body,
            }),
            (_, _, Some(_)) => {
                serde_json::json!({"type": "note.reply", "id": message.id, "at": 0, "body": body})
            }
            _ => continue,
        };
        if !valid_record(&record) {
            continue;
        }
        if let Some(delivery) = delivery
            && handed_over(&state, &record)
        {
            state.deliveries.insert(message.id, delivery.clone());
        }
        state.inbox.push(record);
    }
    state
}

impl State {
    fn new(pairing: Pairing) -> Self {
        Self {
            version: VERSION,
            pairing,
            reservations: 0,
            pending: Vec::new(),
            inbox: Vec::new(),
            seq: 0,
            batch: Vec::new(),
            partial: None,
            deliveries: BTreeMap::new(),
            instances: Vec::new(),
            stale_seq: 0,
            pruned_new: 0,
            dropped: 0,
            slots: BTreeMap::new(),
            section_sent_at: BTreeMap::new(),
            slots_unsupported_ms: 0,
            slots_failures: 0,
            slots_retry_ms: 0,
            queue_retry_ms: 0,
        }
    }

    fn validate(&self) -> Result<()> {
        if self.version != VERSION {
            return Err(format!("state version {} is not supported", self.version).into());
        }
        if self.reservations > LIMIT
            || self.pending.len() > RECORD_LIMIT
            || self.inbox.len() > RECORD_LIMIT
            || self.seq > MAX_SEQ
            || self.batch.len() > MAX_BATCH
            || self.instances.len() > MAX_INSTANCES
            || self.slots.len() > SLOTS as usize
            || self.section_sent_at.len() > MAX_SENT_AT_NAMES
            || self.instances.iter().any(|instance| {
                (!instance.mirror && instance.sessions.len() > MAX_SESSIONS)
                    || instance.sections.len() > SLOTS as usize
            })
        {
            return Err("state exceeds count bound".into());
        }
        let mut instance_ids = HashSet::new();
        for instance in &self.instances {
            let mut threads = HashSet::new();
            if !valid_hex(&instance.id, 32)
                || !instance_ids.insert(&instance.id)
                || instance.pid < 1
                || instance.cwd.len() > MAX_CWD
                || instance.sections.keys().any(|name| !valid_type(name))
                || instance
                    .sessions
                    .iter()
                    .any(|session| session.validate().is_err() || !threads.insert(&session.thread))
            {
                return Err("invalid saved instance".into());
            }
        }
        let mut numbers = HashSet::new();
        if self.slots.iter().any(|(name, slot)| {
            !valid_type(name)
                || slot.n >= SLOTS
                || !numbers.insert(slot.n)
                || !valid_hex(&slot.digest, 64)
                || !valid_hex(&slot.id, 32)
        }) {
            return Err("invalid saved slot".into());
        }
        if self
            .section_sent_at
            .iter()
            .any(|(name, sent_at)| !valid_type(name) || *sent_at > MAX_SENT_AT)
        {
            return Err("invalid saved section sent_at".into());
        }
        if self.batch.iter().any(|id| !valid_hex(id, 32))
            || self.partial.as_ref().is_some_and(|partial| {
                !valid_hex(&partial.stream, 32)
                    || !(2..=MAX_PARTS).contains(&partial.total)
                    || partial.parts.is_empty()
                    || partial.parts.len() as u64 >= partial.total
                    || partial.parts.iter().map(String::len).sum::<usize>() > MAX_STREAM
            })
            || self
                .deliveries
                .values()
                .any(|delivery| delivery.sent_at > MAX_SENT_AT)
        {
            return Err("invalid saved session state".into());
        }
        let ids: HashSet<&str> = self
            .inbox
            .iter()
            .filter(|record| TO_EDITOR.contains(&record_type(record)))
            .map(record_id)
            .collect();
        if !self.deliveries.keys().all(|id| ids.contains(id.as_str())) {
            return Err("saved deliveries do not match the inbox".into());
        }
        Ok(())
    }
}

struct Store {
    dir: PathBuf,
    _lock: File,
}

trait Save {
    fn save(&self, state: &State) -> Result<()>;
}

fn private(path: &Path, directory: bool) -> Result<()> {
    let meta = fs::symlink_metadata(path)?;
    if meta.file_type().is_symlink()
        || meta.is_dir() != directory
        || (!directory && !meta.is_file())
        || meta.uid() != unsafe { libc::geteuid() }
        || meta.mode() & 0o077 != 0
        || (!directory && meta.nlink() != 1)
    {
        return Err(
            "state requires private owned directories and regular single-link files".into(),
        );
    }
    Ok(())
}

fn open_private(path: &Path) -> Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)?;
    private(path, false)?;
    Ok(file)
}

fn read_private(path: &Path, limit: u64) -> Result<Vec<u8>> {
    private(path, false)?;
    let mut bytes = Vec::new();
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?
        .take(limit + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit {
        return Err("state exceeds size bound".into());
    }
    Ok(bytes)
}

fn replace_private(dir: &Path, name: &str, bytes: &[u8]) -> Result<()> {
    let stem = name.trim_end_matches(".json");
    let temp = dir.join(format!(".{stem}-{}", random(16)?));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&temp)?;
    let replaced = file
        .write_all(bytes)
        .and_then(|()| file.sync_all())
        .and_then(|()| fs::rename(&temp, dir.join(name)));
    if let Err(error) = replaced {
        let _ = fs::remove_file(&temp);
        return Err(error.into());
    }
    Ok(())
}

impl Store {
    fn open(dir: &Path) -> Result<Self> {
        match fs::DirBuilder::new().mode(0o700).create(dir) {
            Ok(()) => (),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => (),
            Err(e) => return Err(e.into()),
        }
        private(dir, true)?;
        let dir = fs::canonicalize(dir)?;
        let lock = open_private(&dir.join("lock"))?;
        lock.lock_exclusive()?;
        if let Some(parent) = dir.parent() {
            File::open(parent)?.sync_all()?;
        }
        Ok(Self { dir, _lock: lock })
    }

    fn load(&self) -> Result<State> {
        let bytes = read_private(&self.dir.join("state.json"), STATE_LIMIT)?;
        let versioned: Versioned = serde_json::from_slice(&bytes)?;
        if versioned.version.is_some() {
            let state: State = serde_json::from_slice(&bytes)?;
            state.pairing.validate()?;
            state.validate()?;
            return Ok(state);
        }
        let state = migrate(serde_json::from_slice(&bytes)?);
        state.pairing.validate()?;
        state.validate()?;
        self.save(&state)?;
        Ok(state)
    }

    fn sync_dir(&self) -> Result<()> {
        File::open(&self.dir)?.sync_all()?;
        Ok(())
    }

    fn remove_state(&self) -> Result<()> {
        fs::remove_file(self.dir.join("state.json"))?;
        self.sync_dir()
    }

    fn initialized(&self) -> bool {
        self.dir.join("state.json").symlink_metadata().is_ok()
    }

    fn init(&self, pairing: Pairing) -> Result<()> {
        pairing.validate()?;
        if self.dir.join("state.json").symlink_metadata().is_ok() {
            return Err("state already initialized; refusing overwrite".into());
        }
        self.save(&State::new(pairing))
    }
}

impl Save for Store {
    fn save(&self, state: &State) -> Result<()> {
        let bytes = serde_json::to_vec(state)?;
        if bytes.len() as u64 > STATE_LIMIT {
            return Err("state exceeds size bound".into());
        }
        replace_private(&self.dir, "state.json", &bytes)?;
        self.sync_dir()
    }
}

#[derive(Clone)]
struct Head {
    id: String,
    ack: String,
    envelope: Vec<u8>,
}

trait Relay {
    fn put(&mut self, pending: &Pending) -> Result<u16>;
    fn batch(&mut self) -> Result<Vec<Head>>;
    fn ack(&mut self, token: &str) -> Result<()>;
    fn put_slot(&mut self, n: u64, id: &str, envelope: &str) -> Result<u16>;
}

struct Http {
    client: Client,
    pairing: Pairing,
}

impl Http {
    fn new(pairing: &Pairing) -> Result<Self> {
        Ok(Self {
            client: http_client(Duration::from_secs(15))?,
            pairing: pairing.clone(),
        })
    }

    fn url(&self, sending: bool) -> String {
        format!(
            "{}/v1/mailboxes/{}",
            self.pairing.origin,
            if sending {
                &self.pairing.send.route
            } else {
                &self.pairing.receive.route
            }
        )
    }

    fn wait(&self) -> Result<bool> {
        let status = self
            .client
            .get(format!("{}?wait=8", self.url(false)))
            .bearer_auth(&self.pairing.receive.token)
            .send()
            .map_err(reqwest::Error::without_url)?
            .status()
            .as_u16();
        wait_status(status)
    }
}

fn wait_status(status: u16) -> Result<bool> {
    match status {
        200 => Ok(true),
        204 => Ok(false),
        _ => Err(format!("relay wait returned {status}").into()),
    }
}

fn header(response: &reqwest::blocking::Response, name: &str) -> Result<String> {
    let mut values = response.headers().get_all(name).iter();
    let value = values.next().ok_or("missing relay header")?.to_str()?;
    if values.next().is_some() {
        return Err("duplicate relay header".into());
    }
    Ok(value.into())
}

fn frames(mut bytes: &[u8]) -> Result<Vec<Head>> {
    let mut heads = Vec::new();
    while !bytes.is_empty() {
        let invalid = "invalid relay batch left queued";
        let (head, rest) = bytes.split_at_checked(FRAME_HEADER).ok_or(invalid)?;
        let id = std::str::from_utf8(&head[..32]).map_err(|_| invalid)?;
        let ack = std::str::from_utf8(&head[32..64]).map_err(|_| invalid)?;
        let length = u32::from_be_bytes([head[64], head[65], head[66], head[67]]) as usize;
        let (envelope, rest) = rest.split_at_checked(length).ok_or(invalid)?;
        if !valid_hex(id, 32) || !valid_hex(ack, 32) || heads.len() == MAX_BATCH {
            return Err(invalid.into());
        }
        heads.push(Head {
            id: id.into(),
            ack: ack.into(),
            envelope: envelope.to_vec(),
        });
        bytes = rest;
    }
    Ok(heads)
}

impl Relay for Http {
    fn put(&mut self, pending: &Pending) -> Result<u16> {
        Ok(self
            .client
            .post(format!("{}/{}", self.url(true), pending.id))
            .bearer_auth(&self.pairing.send.token)
            .header("content-type", "application/octet-stream")
            .body(pending.envelope.clone())
            .send()
            .map_err(reqwest::Error::without_url)?
            .status()
            .as_u16())
    }

    fn batch(&mut self) -> Result<Vec<Head>> {
        let response = self
            .client
            .get(format!("{}?max={MAX_BATCH}", self.url(false)))
            .bearer_auth(&self.pairing.receive.token)
            .send()
            .map_err(reqwest::Error::without_url)?;
        if response.status().as_u16() == 204 {
            return Ok(Vec::new());
        }
        if response.status().as_u16() != 200 {
            return Err(format!("relay receive returned {}", response.status().as_u16()).into());
        }
        if header(&response, "content-type")? != "application/octet-stream" {
            return Err("invalid relay headers; batch left queued".into());
        }
        let mut bytes = Vec::new();
        response
            .take((MAX_BATCH_BODY + 1) as u64)
            .read_to_end(&mut bytes)?;
        if bytes.len() > MAX_BATCH_BODY {
            return Err("oversized relay batch left queued".into());
        }
        frames(&bytes)
    }

    fn put_slot(&mut self, n: u64, id: &str, envelope: &str) -> Result<u16> {
        Ok(self
            .client
            .put(format!("{}/slots/{n}", self.url(true)))
            .bearer_auth(&self.pairing.send.token)
            .header("content-type", "application/octet-stream")
            .header("message-id", id)
            .body(envelope.to_owned())
            .send()
            .map_err(reqwest::Error::without_url)?
            .status()
            .as_u16())
    }

    fn ack(&mut self, token: &str) -> Result<()> {
        let status = self
            .client
            .delete(self.url(false))
            .bearer_auth(&self.pairing.receive.token)
            .header("ack-token", token)
            .send()
            .map_err(reqwest::Error::without_url)?
            .status()
            .as_u16();
        if status == 204 {
            Ok(())
        } else {
            Err(format!("relay acknowledgement returned {status}; inbox retained").into())
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RecordInput {
    #[serde(rename = "type")]
    kind: String,
    #[serde(default, deserialize_with = "present")]
    id: Option<String>,
    #[serde(default, deserialize_with = "present")]
    thread: Option<String>,
    #[serde(default, deserialize_with = "present")]
    at: Option<u64>,
    body: Object,
}

fn send_input(bytes: &[u8], pairing: &Pairing, now_ms: u64) -> Result<Vec<serde_json::Value>> {
    let inputs: Vec<RecordInput> = serde_json::from_slice(bytes)
        .map_err(|error| rejected(format!("send input is not a record array: {error}")))?;
    if inputs.is_empty() || inputs.len() > MAX_INPUT_RECORDS {
        return Err(rejected(format!(
            "send requires 1 to {MAX_INPUT_RECORDS} records"
        )));
    }
    let refused = if pairing.role == "editor" {
        TO_EDITOR.as_slice()
    } else {
        TO_APP.as_slice()
    };
    let mut ids = HashSet::new();
    let mut list = Vec::new();
    for input in inputs {
        if refused.contains(&input.kind.as_str())
            || pairing.role == "editor" && input.kind == live::WATCH
        {
            return Err(rejected(format!(
                "the {} role does not send {}",
                pairing.role, input.kind
            )));
        }
        if input.kind == "note" && input.thread.is_some() {
            return Err(rejected(format!(
                "record {} of type note must not carry thread",
                list.len() + 1
            )));
        }
        let id = match input.id {
            Some(id) => id,
            None => random(16)?,
        };
        let mut record = serde_json::json!({
            "type": input.kind,
            "id": id,
            "at": input.at.unwrap_or(now_ms),
            "body": input.body,
        });
        if let Some(thread) = input.thread {
            record["thread"] = thread.into();
        }
        if !valid_body(&record) {
            return Err(rejected(format!(
                "record {} of type {} breaks the record rules",
                list.len() + 1,
                record_type(&record)
            )));
        }
        if !ids.insert(id) {
            return Err(rejected("send records repeat an id"));
        }
        list.push(record);
    }
    Ok(list)
}

fn reserve(
    store: &impl Save,
    state: &mut State,
    list: &[serde_json::Value],
    now_ms: u64,
) -> Result<()> {
    let streams = pack(list).map_err(|_| rejected("records exceed the stream limits"))?;
    let chunks: usize = streams.iter().map(Vec::len).sum();
    if state.pairing.role == "app" && chunks > 1 {
        return Err(rejected("the app role sends at most one chunk per call"));
    }
    if state.reservations + chunks as u64 > LIMIT || state.pending.len() + chunks > RECORD_LIMIT {
        return Err("send reservation or pending bound reached; provision a new pair".into());
    }
    if serde_json::to_vec(state)?.len() + chunks * PENDING_ROOM + 64 > STATE_LIMIT as usize {
        return Err("state exceeds size bound".into());
    }
    let key = key_from_hex(&state.pairing.send.key)?;
    let mut seq = state.reservations;
    state.reservations += chunks as u64;
    store.save(state)?;
    let mut sealed = Vec::with_capacity(chunks);
    for parts in streams {
        let stream = random(16)?;
        let total = parts.len() as u64;
        for (index, data) in parts.into_iter().enumerate() {
            seq += 1;
            let id = random(16)?;
            let chunk = Chunk {
                seq,
                sent_at: now_ms,
                stream: stream.clone(),
                part: index as u64 + 1,
                total,
                data,
            };
            let envelope = encode_chunk(&key, &state.pairing.context(&id, true), &chunk)?;
            sealed.push(Pending { id, envelope });
        }
    }
    state.pending.extend(sealed);
    store.save(state)
}

enum Submission {
    Sent,
    Answered(u16),
    Unanswered(String),
}

impl Submission {
    fn error(self) -> Option<String> {
        match self {
            Self::Sent => None,
            Self::Answered(status) => {
                Some(format!("relay send returned {status}; saved for retry"))
            }
            Self::Unanswered(error) => Some(error),
        }
    }
}

fn submit(
    store: &impl Save,
    state: &mut State,
    relay: &mut impl Relay,
    now_ms: u64,
) -> Result<Submission> {
    while let Some(first) = state.pending.first() {
        match relay.put(first) {
            Ok(201 | 204) => {
                state.pending.remove(0);
                state.queue_retry_ms = 0;
                store.save(state)?;
            }
            failure => {
                state.queue_retry_ms = now_ms.saturating_add(QUEUE_RETRY_MS);
                store.save(state)?;
                return Ok(match failure {
                    Ok(status) => Submission::Answered(status),
                    Err(error) => Submission::Unanswered(error.to_string()),
                });
            }
        }
    }
    Ok(Submission::Sent)
}

fn retry<R: Relay>(
    store: &impl Save,
    state: &mut State,
    connect: impl FnOnce() -> Result<R>,
    now_ms: u64,
) -> Result<serde_json::Value> {
    if !state.pending.is_empty()
        && let Some(error) = submit(store, state, &mut connect()?, now_ms)?.error()
    {
        return Err(error.into());
    }
    Ok(serde_json::json!({"status":"sent","pending":0}))
}

fn send(
    store: &impl Save,
    state: &mut State,
    relay: &mut impl Relay,
    bytes: &[u8],
    now_ms: u64,
) -> Result<serde_json::Value> {
    let list = send_input(bytes, &state.pairing, now_ms)?;
    let ids: Vec<&str> = list.iter().map(record_id).collect();
    reserve(store, state, &list, now_ms)?;
    let failure = if queue_backing_off(state, now_ms) {
        Some(BACKOFF_QUEUED.to_owned())
    } else {
        submit(store, state, relay, now_ms)?.error()
    };
    Ok(match failure {
        None => serde_json::json!({"status":"sent","ids":ids,"pending":0}),
        Some(error) => serde_json::json!({
            "status": "queued",
            "ids": ids,
            "pending": state.pending.len(),
            "error": error,
        }),
    })
}

fn assemble(state: &mut State, chunk: Chunk) -> Option<String> {
    let earlier = state.partial.take();
    if chunk.total == 1 {
        return Some(chunk.data);
    }
    let mut partial = match earlier {
        Some(partial)
            if partial.stream == chunk.stream
                && partial.total == chunk.total
                && partial.parts.len() as u64 + 1 == chunk.part =>
        {
            partial
        }
        _ if chunk.part == 1 => Partial {
            stream: chunk.stream,
            total: chunk.total,
            parts: Vec::new(),
        },
        _ => return None,
    };
    partial.parts.push(chunk.data);
    if partial.parts.iter().map(String::len).sum::<usize>() > MAX_STREAM {
        return None;
    }
    if (partial.parts.len() as u64) < partial.total {
        state.partial = Some(partial);
        return None;
    }
    Some(partial.parts.concat())
}

struct Inbox {
    ids: HashSet<String>,
    sizes: Vec<usize>,
}

impl Inbox {
    fn new(state: &State) -> Result<Self> {
        Ok(Self {
            ids: state
                .inbox
                .iter()
                .map(|record| record_id(record).to_owned())
                .collect(),
            sizes: state
                .inbox
                .iter()
                .map(|record| Ok(serde_json::to_vec(record)?.len() + 1))
                .collect::<Result<_>>()?,
        })
    }

    fn keep(&mut self, state: &mut State, record: serde_json::Value, sent_at: u64) -> Result<()> {
        let id = record_id(&record).to_owned();
        if !self.ids.insert(id.clone()) {
            return Ok(());
        }
        let size = serde_json::to_vec(&record)?.len() + 1;
        prune(state, &mut self.sizes, size);
        if handed_over(state, &record) {
            state.deliveries.insert(
                id,
                Delivery {
                    sent_at,
                    state: DeliveryState::New,
                },
            );
        }
        state.inbox.push(record);
        self.sizes.push(size);
        Ok(())
    }
}

fn receive(store: &Store, state: &mut State, relay: &mut impl Relay) -> Result<serde_json::Value> {
    let key = key_from_hex(&state.pairing.receive.key)?;
    let editor = state.pairing.role == "editor";
    let mut inbox: Option<Inbox> = None;
    for _ in 0..MAX_BATCHES {
        let heads = relay.batch()?;
        let Some(last) = heads.last() else {
            break;
        };
        if inbox.is_none() {
            inbox = Some(Inbox::new(state)?);
        }
        let known = inbox.as_mut().ok_or("inbox sizes missing")?;
        for head in &heads {
            if state.batch.contains(&head.id) {
                continue;
            }
            let context = state.pairing.context(&head.id, false);
            let Some(chunk) = std::str::from_utf8(&head.envelope)
                .ok()
                .filter(|envelope| envelope.len() <= MAX_WIRE)
                .and_then(|envelope| decode_chunk(&key, &context, envelope).ok())
            else {
                state.dropped = state.dropped.saturating_add(1);
                continue;
            };
            if chunk.seq <= state.seq {
                if !(editor && live::only_watches(&chunk)) {
                    state.stale_seq = state.stale_seq.saturating_add(1);
                }
                continue;
            }
            state.seq = chunk.seq;
            let sent_at = chunk.sent_at;
            let Some(data) = assemble(state, chunk) else {
                continue;
            };
            let Ok(list) = records(&data) else {
                state.dropped = state.dropped.saturating_add(1);
                continue;
            };
            for record in list {
                if editor && record_type(&record) == live::WATCH {
                    live::watched(&store.dir, sent_at, now_ms()?);
                    continue;
                }
                known.keep(state, record, sent_at)?;
            }
        }
        state.batch = heads.iter().map(|head| head.id.clone()).collect();
        store.save(state)?;
        relay.ack(&last.ack)?;
    }
    inbox_page(state, 0)
}

fn prune(state: &mut State, sizes: &mut Vec<usize>, incoming: usize) {
    let mut total: usize = sizes.iter().sum();
    while !state.inbox.is_empty()
        && (state.inbox.len() >= RECORD_LIMIT || total + incoming > INBOX_BUDGET)
    {
        let index = state
            .inbox
            .iter()
            .position(|record| {
                state
                    .deliveries
                    .get(record_id(record))
                    .is_none_or(|delivery| delivery.state != DeliveryState::New)
            })
            .unwrap_or_else(|| {
                state.pruned_new += 1;
                0
            });
        let removed = state.inbox.remove(index);
        state.deliveries.remove(record_id(&removed));
        total -= sizes.remove(index);
    }
}

fn provision(value: &str, listen: &str) -> Result<serde_json::Value> {
    origin(value)?;
    let address: SocketAddr = listen.parse()?;
    if !address.ip().is_loopback() {
        return Err("relay listen must be loopback".into());
    }
    let provisioned = provision_pair(value)?;
    Ok(serde_json::json!({
        "editor": provisioned.editor,
        "app": provisioned.app,
        "relay": {"listen": listen, "routes": provisioned.routes},
        "check": approval_check(&provisioned.routes)?,
    }))
}

struct Terminal<'a> {
    output: &'a mut dyn Write,
    input: &'a mut dyn std::io::BufRead,
}

fn pair(
    store: &Store,
    value: &str,
    label: &str,
    slots: &mut dyn SlotTransport,
    secrets: EditorSecrets,
    timing: Timing,
    terminal: Terminal,
) -> Result<serde_json::Value> {
    let provisioned = provision_pair(value)?;
    let editor = editor_session(EditorRun {
        transport: slots,
        origin: value,
        label,
        provisioned,
        secrets,
        timing,
        modulus: SAS_MODULUS,
        output: terminal.output,
        input: terminal.input,
        commit: &mut |pairing| store.init(pairing.clone()),
        rollback: &mut || store.remove_state(),
    })?;
    Ok(serde_json::json!({"status":"initialized","pair":editor.pair,"label":label}))
}

fn within_limit(cmd: &str, bytes: Vec<u8>) -> Result<Vec<u8>> {
    if bytes.len() <= MAX_INPUT {
        Ok(bytes)
    } else if cmd == "send" {
        Err(rejected("stdin exceeds 1 MiB"))
    } else {
        Err("stdin exceeds 1 MiB".into())
    }
}

fn input(cmd: &str) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    std::io::stdin()
        .take(MAX_INPUT as u64 + 1)
        .read_to_end(&mut bytes)?;
    within_limit(cmd, bytes)
}

fn saved(record: &serde_json::Value) -> Result<&serde_json::Value> {
    if valid_record(record) {
        Ok(record)
    } else {
        Err("invalid saved inbox record".into())
    }
}

fn reply(store: &Store, state: &mut State, id: &str) -> Result<serde_json::Value> {
    let Some(record) = state
        .inbox
        .iter()
        .find(|record| {
            record_type(record) == "note.reply"
                && record["body"]["reply"] == id
                && valid_body(record)
        })
        .cloned()
    else {
        return Ok(serde_json::Value::Null);
    };
    if let Some(delivery) = state.deliveries.get_mut(record_id(&record))
        && delivery.state != DeliveryState::Answered
    {
        delivery.state = DeliveryState::Answered;
        store.save(state)?;
    }
    Ok(record)
}

fn inbox_page(state: &State, offset: usize) -> Result<serde_json::Value> {
    let page = state
        .inbox
        .iter()
        .rev()
        .skip(offset)
        .take(INBOX_PAGE_SIZE)
        .map(saved)
        .collect::<Result<Vec<_>>>()?;
    Ok(serde_json::to_value(page)?)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SyncInput {
    instance: String,
    pid: i64,
    sessions: Vec<Session>,
    #[serde(default, deserialize_with = "present")]
    cwd: Option<String>,
    #[serde(default)]
    sections: serde_json::Value,
    #[serde(default)]
    waiting: Vec<String>,
    #[serde(default)]
    leave: bool,
    #[serde(default)]
    mirror: bool,
}

fn start_time(stat: &str) -> Option<u64> {
    let (_, rest) = stat.rsplit_once(')')?;
    rest.split_ascii_whitespace().nth(19)?.parse().ok()
}

fn proc_stat(pid: i32) -> Option<String> {
    fs::read_to_string(format!("/proc/{pid}/stat")).ok()
}

fn host_from(buffer: &[u8]) -> String {
    let end = buffer
        .iter()
        .position(|byte| *byte == 0)
        .unwrap_or(buffer.len());
    cut(&String::from_utf8_lossy(&buffer[..end]), MAX_HOST).into()
}

fn host_name() -> String {
    let mut buffer = [0u8; 256];
    if unsafe { libc::gethostname(buffer.as_mut_ptr().cast(), buffer.len()) } != 0 {
        return String::new();
    }
    host_from(&buffer)
}

fn alive(instance: &Instance, stat: &dyn Fn(i32) -> Option<String>) -> bool {
    if unsafe { libc::kill(instance.pid, 0) } != 0
        && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
    {
        return false;
    }
    match (
        instance.start,
        stat(instance.pid).as_deref().and_then(start_time),
    ) {
        (Some(stored), Some(current)) => stored == current,
        _ => true,
    }
}

fn clean_title(title: &str) -> String {
    let mut clean: String = title
        .chars()
        .map(|c| if c.is_ascii_control() { ' ' } else { c })
        .collect();
    clean.truncate(cut(&clean, MAX_TITLE).len());
    if clean.trim().is_empty() {
        "Untitled".into()
    } else {
        clean
    }
}

struct Merge {
    kept: Vec<Session>,
    owners: HashMap<String, usize>,
    cut: HashSet<String>,
}

fn merge(instances: &[Instance]) -> Merge {
    let mut seen = HashSet::new();
    let mut kept = Vec::new();
    let mut owners = HashMap::new();
    let mut cut = HashSet::new();
    for (index, instance) in instances.iter().enumerate() {
        for session in &instance.sessions {
            if !seen.insert(session.thread.clone()) {
                continue;
            }
            if instance.mirror || kept.len() < MAX_SESSIONS {
                owners.insert(session.thread.clone(), index);
            }
            if kept.len() < MAX_SESSIONS {
                kept.push(session.clone());
            } else {
                cut.insert(session.thread.clone());
            }
        }
    }
    Merge { kept, owners, cut }
}

fn slot_number(state: &State, name: &str) -> Option<u64> {
    state
        .slots
        .get(name)
        .map(|slot| slot.n)
        .or_else(|| (0..SLOTS).find(|n| state.slots.values().all(|slot| slot.n != *n)))
}

struct Local<'a> {
    now_ms: u64,
    host: &'a str,
    stat: &'a dyn Fn(i32) -> Option<String>,
    system: serde_json::Value,
    lease_ms: Option<u64>,
}

struct Registration {
    instance: String,
    pid: i32,
    cwd: String,
    sessions: Vec<Session>,
    sections: BTreeMap<String, Object>,
    refused: Vec<(String, String)>,
    leave: bool,
    mirror: bool,
}

fn sync_input(bytes: &[u8]) -> Result<Registration> {
    let input: SyncInput = serde_json::from_slice(bytes)?;
    let pid = i32::try_from(input.pid)
        .ok()
        .filter(|pid| *pid >= 1)
        .ok_or("sync pid must be between 1 and 2147483647")?;
    if !valid_hex(&input.instance, 32) {
        return Err("sync instance must be 32 lowercase hexadecimal characters".into());
    }
    if (!input.mirror && input.sessions.len() > MAX_SESSIONS) || input.waiting.len() > MAX_SESSIONS
    {
        return Err(format!(
            "sync accepts at most {MAX_SESSIONS} sessions and {MAX_SESSIONS} waiting IDs"
        )
        .into());
    }
    if input.leave && !(input.sessions.is_empty() && input.waiting.is_empty()) {
        return Err("leave requires empty sessions and waiting".into());
    }
    if !input.waiting.iter().all(|id| valid_hex(id, 32)) {
        return Err("sync waiting IDs must be 32 lowercase hexadecimal characters".into());
    }
    let mut threads = HashSet::new();
    let mut sessions = Vec::new();
    for session in input.sessions {
        let session = Session {
            title: clean_title(&session.title),
            ..session
        };
        session.validate()?;
        if !threads.insert(session.thread.clone()) {
            return Err("sync sessions repeat a thread".into());
        }
        sessions.push(session);
    }
    let supplied = match input.sections {
        serde_json::Value::Object(map) => map,
        serde_json::Value::Null => Object::new(),
        serde_json::Value::Array(list) if list.is_empty() => Object::new(),
        _ => return Err("sync sections must be an object".into()),
    };
    if supplied.len() > SLOTS as usize {
        return Err(format!("sync accepts at most {SLOTS} sections").into());
    }
    let mut sections = BTreeMap::new();
    let mut refused = Vec::new();
    for (name, body) in supplied {
        if name == live::STATS {
            refused.push((name, "the name belongs to the helper".to_owned()));
            continue;
        }
        if !valid_type(&name) || name == "sessions" || name == "machine" {
            return Err(format!("sync section name {name:?} is not allowed").into());
        }
        let serde_json::Value::Object(body) = body else {
            refused.push((name, "body is not an object".to_owned()));
            continue;
        };
        if serde_json::to_vec(&body)?.len() > MAX_SECTION_BODY {
            refused.push((name, format!("body exceeds {MAX_SECTION_BODY} bytes")));
            continue;
        }
        sections.insert(name, body);
    }
    Ok(Registration {
        instance: input.instance,
        pid,
        cwd: cut(input.cwd.as_deref().unwrap_or_default(), MAX_CWD).into(),
        sessions,
        sections,
        refused,
        leave: input.leave,
        mirror: input.mirror,
    })
}

fn register(
    state: &mut State,
    input: Registration,
    stat: &dyn Fn(i32) -> Option<String>,
) -> Result<bool> {
    let mut instances: Vec<Instance> = state
        .instances
        .iter()
        .filter(|instance| alive(instance, stat))
        .cloned()
        .collect();
    let start = stat(input.pid).as_deref().and_then(start_time);
    let position = instances
        .iter()
        .position(|i| i.id == input.instance)
        .or_else(|| {
            instances.iter().position(|i| {
                !input.leave && i.pid == input.pid && i.start.is_some() && i.start == start
            })
        });
    if input.leave {
        if let Some(index) = position {
            instances.remove(index);
        }
    } else if let Some(index) = position {
        let instance = &mut instances[index];
        if instance.pid != input.pid || instance.start.is_none() {
            instance.start = start;
        }
        instance.id = input.instance;
        instance.pid = input.pid;
        instance.mirror = input.mirror;
        instance.cwd = input.cwd;
        instance.sessions = input.sessions;
        instance.sections = input.sections;
    } else {
        if instances.len() >= MAX_INSTANCES {
            return Err(format!(
                "sync refused: {MAX_INSTANCES} Neovim instances are already registered"
            )
            .into());
        }
        instances.push(Instance {
            id: input.instance,
            pid: input.pid,
            start,
            mirror: input.mirror,
            cwd: input.cwd,
            sessions: input.sessions,
            sections: input.sections,
        });
    }
    let changed = instances != state.instances;
    state.instances = instances;
    Ok(changed)
}

fn sessions_body(kept: &[Session], left_out: usize, now_ms: u64) -> Result<Object> {
    let mut sorted = kept.to_vec();
    sorted.sort_by(|a, b| {
        a.title
            .to_lowercase()
            .cmp(&b.title.to_lowercase())
            .then_with(|| a.title.cmp(&b.title))
            .then_with(|| a.thread.cmp(&b.thread))
    });
    let build = |count: usize, limit: usize| -> Result<Object> {
        let items: Vec<Session> = sorted[..count]
            .iter()
            .map(|session| Session {
                title: cut(&session.title, limit).into(),
                ..session.clone()
            })
            .collect();
        Ok(object(serde_json::json!({
            "items": serde_json::to_value(items)?,
            "cut": left_out + sorted.len() - count,
        })))
    };
    let fits = |body: &Object| {
        section_len(&Section {
            name: "sessions".into(),
            sent_at: now_ms.min(MAX_SENT_AT),
            body: body.clone(),
        })
        .is_ok_and(|length| length <= MAX_PAYLOAD)
    };
    let whole = build(sorted.len(), MAX_TITLE)?;
    if fits(&whole) {
        return Ok(whole);
    }
    let (mut low, mut high, by_count) = if fits(&build(sorted.len(), MIN_TITLE)?) {
        (MIN_TITLE, MAX_TITLE, false)
    } else {
        (0, sorted.len(), true)
    };
    let sized = |value: usize| {
        if by_count {
            build(value, MIN_TITLE)
        } else {
            build(sorted.len(), value)
        }
    };
    while high - low > 1 {
        let middle = low + (high - low) / 2;
        if fits(&sized(middle)?) {
            low = middle;
        } else {
            high = middle;
        }
    }
    sized(low)
}

fn sections(state: &State, merged: &Merge, local: &Local) -> Result<Vec<(String, Object)>> {
    let instances: Vec<serde_json::Value> = state
        .instances
        .iter()
        .map(|instance| {
            serde_json::json!({
                "id": instance.id,
                "cwd": instance.cwd,
                "sessions": instance.sessions.len(),
            })
        })
        .collect();
    let machine = object(serde_json::json!({
        "host": local.host,
        "instances": instances,
        "system": local.system,
        "live": true,
    }));
    let mut list = vec![
        (
            "sessions".to_owned(),
            sessions_body(&merged.kept, merged.cut.len(), local.now_ms)?,
        ),
        ("machine".to_owned(), machine),
    ];
    let names: BTreeSet<&String> = state
        .instances
        .iter()
        .flat_map(|instance| instance.sections.keys())
        .filter(|name| *name != live::STATS)
        .collect();
    for name in names {
        let entries: Vec<serde_json::Value> = state
            .instances
            .iter()
            .filter_map(|instance| {
                instance
                    .sections
                    .get(name)
                    .map(|body| serde_json::json!({"id": instance.id, "body": body}))
            })
            .collect();
        list.push((
            name.clone(),
            object(serde_json::json!({"instances": entries})),
        ));
    }
    Ok(list)
}

fn expired_at(stamp: u64, now_ms: u64, window: u64) -> bool {
    stamp > now_ms || now_ms - stamp >= window
}

fn hold_left(encrypted_ms: u64, now_ms: u64) -> Option<u64> {
    let left = encrypted_ms.saturating_add(HOLD_MS).checked_sub(now_ms)?;
    (1..2 * HOLD_MS).contains(&left).then_some(left)
}

fn unsupported(state: &State, now_ms: u64) -> bool {
    state.slots_unsupported_ms != 0
        && !expired_at(state.slots_unsupported_ms, now_ms, UNSUPPORTED_MS)
}

fn waiting(retry_ms: u64, max_ms: u64, now_ms: u64) -> bool {
    retry_ms > now_ms && retry_ms - now_ms <= max_ms
}

fn queue_backing_off(state: &State, now_ms: u64) -> bool {
    waiting(state.queue_retry_ms, QUEUE_RETRY_MS, now_ms)
}

fn slots_backing_off(state: &State, now_ms: u64) -> bool {
    waiting(state.slots_retry_ms, SLOT_RETRY_MAX_MS, now_ms)
}

fn slot_failure(state: &mut State, now_ms: u64) {
    state.slots_failures = state.slots_failures.saturating_add(1);
    let shift = state.slots_failures.saturating_sub(1).min(16) as u32;
    let delay = SLOT_RETRY_FIRST_MS
        .saturating_mul(1 << shift)
        .min(SLOT_RETRY_MAX_MS);
    state.slots_retry_ms = now_ms.saturating_add(delay);
}

struct SlotReport {
    status: &'static str,
    error: Option<String>,
    held_ms: Option<u64>,
    section_errors: Vec<serde_json::Value>,
    changed: bool,
    checked: bool,
}

impl SlotReport {
    fn ended(mut self, status: &'static str, error: Option<String>) -> Result<Self> {
        self.status = status;
        self.error = error;
        Ok(self)
    }
}

fn wait(dir: &Path, request: impl FnOnce(&Pairing) -> Result<bool>) -> Result<serde_json::Value> {
    let pairing = Store::open(dir)?.load()?.pairing;
    let ready = request(&pairing)?;
    Ok(serde_json::json!({"status": if ready { "ready" } else { "empty" }}))
}

fn remember_sent_at(state: &mut State, name: &str, sent_at: u64) {
    state.section_sent_at.insert(name.to_owned(), sent_at);
    while state.section_sent_at.len() > MAX_SENT_AT_NAMES {
        let lowest = state
            .section_sent_at
            .iter()
            .filter(|(listed, _)| !state.slots.contains_key(*listed))
            .min_by_key(|(_, stamp)| **stamp)
            .map(|(listed, _)| listed.clone());
        let Some(lowest) = lowest else {
            break;
        };
        state.section_sent_at.remove(&lowest);
    }
}

fn canonical(value: &serde_json::Value) -> serde_json::Value {
    match value {
        serde_json::Value::Object(members) => {
            let mut sorted: Vec<(&String, &serde_json::Value)> = members.iter().collect();
            sorted.sort_by_key(|(name, _)| *name);
            serde_json::Value::Object(
                sorted
                    .into_iter()
                    .map(|(name, member)| (name.clone(), canonical(member)))
                    .collect(),
            )
        }
        serde_json::Value::Array(list) => {
            serde_json::Value::Array(list.iter().map(canonical).collect())
        }
        other => other.clone(),
    }
}

fn write_slots(
    store: &impl Save,
    state: &mut State,
    relay: &mut impl Relay,
    supplied: Vec<(String, Object)>,
    now_ms: u64,
    leave: bool,
) -> Result<SlotReport> {
    let mut report = SlotReport {
        status: "unchanged",
        error: None,
        held_ms: None,
        section_errors: Vec::new(),
        changed: false,
        checked: false,
    };
    let mut exhausted = false;
    let mapped = state.slots.len();
    state.slots.retain(|name, slot| {
        supplied.iter().any(|(listed, _)| listed == name)
            || now_ms.saturating_sub(slot.written_ms.max(slot.encrypted_ms)) < SLOT_EXPIRY_MS
    });
    report.changed = state.slots.len() != mapped;
    for (name, body) in supplied {
        let digest = hex(&sha256(&serde_json::to_vec(&canonical(
            &serde_json::Value::Object(body.clone()),
        ))?));
        let existing = state.slots.get(&name);
        let same = existing.is_some_and(|slot| slot.digest == digest);
        let window = if name == "machine" {
            MACHINE_TOUCH_MS
        } else {
            TOUCH_MS
        };
        let stale = existing.is_some_and(|slot| {
            now_ms
                .checked_sub(slot.written_ms.max(slot.encrypted_ms))
                .is_some_and(|age| age >= REFRESH_MS)
        });
        if existing
            .is_some_and(|slot| same && !stale && !expired_at(slot.written_ms, now_ms, window))
        {
            continue;
        }
        if unsupported(state, now_ms) {
            return report.ended("unsupported", None);
        }
        if !leave && slots_backing_off(state, now_ms) {
            return report.ended("retrying", None);
        }
        let due = existing.is_some_and(|slot| expired_at(slot.written_ms, now_ms, window));
        if !same || stale {
            if let Some(wait) = existing
                .filter(|_| !leave)
                .and_then(|slot| hold_left(slot.encrypted_ms, now_ms))
            {
                report.held_ms = Some(report.held_ms.map_or(wait, |held| held.min(wait)));
                continue;
            }
            let Some(n) = slot_number(state, &name) else {
                report.section_errors.push(serde_json::json!({
                    "name": name,
                    "error": format!("all {SLOTS} slots hold other sections"),
                }));
                continue;
            };
            if state.reservations >= LIMIT {
                exhausted = true;
                if !due {
                    continue;
                }
            } else {
                let previous = existing
                    .map(|slot| slot.sent_at.max(slot.encrypted_ms))
                    .max(state.section_sent_at.get(&name).copied());
                let sent_at =
                    previous.map_or(now_ms, |previous| now_ms.max(previous.saturating_add(1)));
                state.reservations += 1;
                store.save(state)?;
                let sealed = random(16).and_then(|id| {
                    let section = Section {
                        name: name.clone(),
                        sent_at,
                        body,
                    };
                    let envelope = encode_section(
                        &key_from_hex(&state.pairing.send.key)?,
                        &state.pairing.context(&id, true),
                        &section,
                    )?;
                    Ok((id, envelope))
                });
                let (id, envelope) = match sealed {
                    Ok(sealed) => sealed,
                    Err(error) => {
                        slot_failure(state, now_ms);
                        report.changed = true;
                        return report.ended(
                            "failed",
                            Some(format!("slot envelope encoding failed: {error}")),
                        );
                    }
                };
                state.slots.insert(
                    name.clone(),
                    Slot {
                        n,
                        digest,
                        id,
                        envelope,
                        encrypted_ms: now_ms,
                        written_ms: 0,
                        sent_at,
                    },
                );
                remember_sent_at(state, &name, sent_at);
                store.save(state)?;
            }
        }
        let slot = state.slots.get_mut(&name).ok_or("slot entry missing")?;
        let outcome = relay.put_slot(slot.n, &slot.id, &slot.envelope);
        report.changed = true;
        match outcome {
            Ok(204) => {
                slot.written_ms = now_ms;
                state.slots_failures = 0;
                state.slots_retry_ms = 0;
                state.slots_unsupported_ms = 0;
                report.status = "sent";
            }
            Ok(404 | 405) => {
                state.slots_unsupported_ms = now_ms;
                state.slots_failures = 0;
                state.slots_retry_ms = 0;
                return report.ended("unsupported", None);
            }
            failure => {
                slot_failure(state, now_ms);
                let error = match failure {
                    Ok(status) => format!("relay slot write returned {status}"),
                    Err(error) => format!("relay slot write failed: {error}"),
                };
                return report.ended("failed", Some(error));
            }
        }
    }
    report.checked = true;
    if exhausted {
        return report.ended("failed", Some("send reservations exhausted".into()));
    }
    Ok(report)
}

fn sync(
    store: &impl Save,
    state: &mut State,
    relay: &mut impl Relay,
    bytes: &[u8],
    local: &Local,
) -> Result<serde_json::Value> {
    if state.pairing.role != "editor" {
        return Err("sync requires the editor role".into());
    }
    let input = sync_input(bytes)?;
    let now_ms = local.now_ms;
    let leave = input.leave;
    let instance = input.instance.clone();
    let mut section_errors: Vec<serde_json::Value> = input
        .refused
        .iter()
        .map(|(name, error)| serde_json::json!({"name": name, "error": error}))
        .collect();
    let mut changed = register(state, input, local.stat)?;
    let submitted = if state.pending.is_empty() || queue_backing_off(state, now_ms) {
        Submission::Sent
    } else {
        submit(store, state, relay, now_ms)?
    };
    let merged = merge(&state.instances);
    let caller = state.instances.iter().position(|i| i.id == instance);
    let cut: Vec<String> = caller
        .map(|index| {
            state.instances[index]
                .sessions
                .iter()
                .filter(|s| merged.cut.contains(&s.thread))
                .map(|s| s.thread.clone())
                .collect()
        })
        .unwrap_or_default();
    let supplied = sections(state, &merged, local)?;
    let report = match submitted {
        Submission::Unanswered(error) => SlotReport {
            status: "failed",
            error: Some(format!("pending submission failed: {error}")),
            held_ms: None,
            section_errors: Vec::new(),
            changed: false,
            checked: false,
        },
        _ => write_slots(store, state, relay, supplied, now_ms, leave)?,
    };
    let mut output = serde_json::json!({"status":"ok","slots":report.status,"cut":cut});
    if let Some(error) = report.error {
        output["slots_error"] = error.into();
    }
    if changed || report.changed {
        store.save(state)?;
        changed = false;
    }
    if leave {
        return Ok(output);
    }
    let mut deliver = Vec::new();
    let mut undeliverable = Vec::new();
    let mut more = false;
    let mut updates = Vec::new();
    for record in &state.inbox {
        let id = record_id(record);
        let Some(delivery) = state.deliveries.get(id) else {
            continue;
        };
        if delivery.state != DeliveryState::New
            || !matches!(record_type(record), "session.send" | "session.answer")
        {
            continue;
        }
        let thread = saved(record)?["thread"]
            .as_str()
            .ok_or("invalid saved delivery")?;
        let reason = if now_ms.abs_diff(delivery.sent_at) > CLOCK_WINDOW_MS {
            Some("clock")
        } else if merged.owners.contains_key(thread) {
            None
        } else if merged.cut.contains(thread) {
            Some("cut")
        } else {
            Some("unlisted")
        };
        let mine = merged.owners.get(thread).copied() == caller && caller.is_some();
        if reason.is_none() && !mine {
            continue;
        }
        if deliver.len() + undeliverable.len() == INBOX_PAGE_SIZE {
            more = true;
            break;
        }
        match reason {
            Some(reason) => {
                undeliverable.push(serde_json::json!({"record":record,"reason":reason}));
                updates.push((id.to_owned(), DeliveryState::Reported));
            }
            None => {
                deliver.push(record.clone());
                updates.push((id.to_owned(), DeliveryState::Delivered));
            }
        }
    }
    for (id, delivery_state) in updates {
        if let Some(delivery) = state.deliveries.get_mut(&id) {
            delivery.state = delivery_state;
            changed = true;
        }
    }
    if let Some(held_ms) = report.held_ms {
        output["held_ms"] = held_ms.into();
    }
    output["pending"] = state.pending.len().into();
    output["deliver"] = deliver.into();
    output["undeliverable"] = undeliverable.into();
    output["stale_seq"] = state.stale_seq.into();
    output["pruned_new"] = state.pruned_new.into();
    output["dropped"] = state.dropped.into();
    output["reservations_left"] = (LIMIT - state.reservations).into();
    section_errors.extend(report.section_errors);
    if let Some(left) = local.lease_ms
        && !unsupported(state, now_ms)
    {
        let refusal = if live::affordable(state) == 0 {
            Some("10 percent of the send reservations or fewer remain".to_owned())
        } else if slot_number(state, live::STATS).is_none() {
            Some(format!("all {SLOTS} slots hold other sections"))
        } else {
            None
        };
        if let Some(error) = refusal {
            section_errors.push(serde_json::json!({"name": live::STATS, "error": error}));
        } else {
            output["live_ms"] = left.into();
        }
    }
    output["section_errors"] = section_errors.into();
    output["sections_checked"] = report.checked.into();
    output["more"] = more.into();
    if state.stale_seq != 0 || state.pruned_new != 0 || state.dropped != 0 {
        state.stale_seq = 0;
        state.pruned_new = 0;
        state.dropped = 0;
        changed = true;
    }
    if changed {
        store.save(state)?;
    }
    Ok(output)
}

fn now_ms() -> Result<u64> {
    Ok(SystemTime::now()
        .duration_since(UNIX_EPOCH)?
        .as_millis()
        .try_into()?)
}

fn inbox_offset(value: &str) -> Result<usize> {
    if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err("inbox offset must be an unsigned decimal integer".into());
    }
    value
        .parse()
        .map_err(|_| "inbox offset out of range".into())
}

fn run(args: &[String]) -> Result<serde_json::Value> {
    if args.len() < 3 || args[0] != "--state" {
        return Err("usage: straps-message-client --state DIR init|send|retry|receive|sync|live|wait|inbox [OFFSET]|reply ID|provision ORIGIN LISTEN|pair ORIGIN LABEL".into());
    }
    if args[2] == "provision" && args.len() == 5 {
        return provision(&args[3], &args[4]);
    }
    if args[2] == "pair" && args.len() == 5 {
        origin(&args[3])?;
        if !valid_label(&args[4]) {
            return Err(
                "label must be 1-64 UTF-8 bytes without control, format, line separator or paragraph separator characters, and without leading, trailing or repeated spaces".into(),
            );
        }
        let store = Store::open(Path::new(&args[1]))?;
        if store.initialized() {
            return Err("state already initialized; refusing overwrite. To pair again, delete the state directory first".into());
        }
        let mut slots = HttpSlots::new(&args[3])?;
        let stdin = std::io::stdin();
        let terminal = Terminal {
            output: &mut std::io::stderr(),
            input: &mut stdin.lock(),
        };
        return pair(
            &store,
            &args[3],
            &args[4],
            &mut slots,
            EditorSecrets::random()?,
            Timing::default(),
            terminal,
        );
    }
    let cmd = args[2].as_str();
    let offset = match (cmd, &args[3..]) {
        ("inbox", [offset]) => inbox_offset(offset)?,
        ("reply", [id]) if valid_hex(id, 32) => 0,
        ("reply", _) => {
            return Err("reply requires one 32-character lowercase hexadecimal ID".into());
        }
        ("init" | "send" | "retry" | "receive" | "sync" | "live" | "wait" | "inbox", []) => 0,
        (_, []) => return Err("unknown command".into()),
        _ => return Err("unexpected arguments".into()),
    };
    if cmd == "wait" {
        return wait(Path::new(&args[1]), |pairing| Http::new(pairing)?.wait());
    }
    if cmd == "live" {
        return live::command(Path::new(&args[1]));
    }
    let bytes = if matches!(cmd, "init" | "send" | "retry" | "sync") {
        input(cmd)?
    } else {
        Vec::new()
    };
    if cmd == "retry" && !bytes.is_empty() {
        return Err("retry requires empty stdin".into());
    }
    let store = Store::open(Path::new(&args[1]))?;
    if cmd == "init" {
        store.init(serde_json::from_slice(&bytes)?)?;
        return Ok(serde_json::json!({"status":"initialized"}));
    }
    let mut state = store.load()?;
    if cmd == "inbox" {
        return inbox_page(&state, offset);
    }
    if cmd == "reply" {
        return reply(&store, &mut state, &args[3]);
    }
    if cmd == "retry" {
        let pairing = state.pairing.clone();
        return retry(&store, &mut state, || Http::new(&pairing), now_ms()?);
    }
    if cmd == "send" {
        send_input(&bytes, &state.pairing, now_ms()?)?;
    }
    let mut http = Http::new(&state.pairing)?;
    match cmd {
        "receive" => receive(&store, &mut state, &mut http),
        "send" => send(&store, &mut state, &mut http, &bytes, now_ms()?),
        _ => {
            let now = now_ms()?;
            let local = Local {
                now_ms: now,
                host: &host_name(),
                stat: &proc_stat,
                system: live::describe(&store.dir),
                lease_ms: live::lease_left(&store.dir, now),
            };
            sync(&store, &mut state, &mut http, &bytes, &local)
        }
    }
}

fn main() {
    let args: Vec<_> = env::args().skip(1).collect();
    match run(&args) {
        Ok(value) => println!("{value}"),
        Err(error) => {
            eprintln!("straps-message-client: {error}");
            std::process::exit(exit_status(error.as_ref()));
        }
    }
}
