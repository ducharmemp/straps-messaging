#[cfg(test)]
mod cli_tests;

use fs2::FileExt;
use reqwest::blocking::Client;
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    env,
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    net::SocketAddr,
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use straps_message_client::{
    MAX_SENT_AT, MAX_SEQ, MAX_SESSIONS, MAX_TEXT, MAX_TITLE, MAX_WIRE, Payload, Roster,
    RosterSession, decode,
    document::{
        Fallible as Result, Pairing, approval_check, hex, http_client, origin, provision_pair,
        random, valid_hex, valid_label,
    },
    encode, encode_roster, key_from_hex,
    pairing::{
        EditorRun, EditorSecrets, HttpSlots, SAS_MODULUS, SlotTransport, Timing, editor_session,
    },
    valid_title,
};
const LIMIT: u64 = 1 << 20;
const RECORD_LIMIT: usize = 4096;
const INBOX_PAGE_SIZE: usize = 16;
const STATE_LIMIT: u64 = 128 * 1024 * 1024;
const INBOX_BUDGET: usize = (STATE_LIMIT / 2) as usize;
const MAX_INSTANCES: usize = 16;
const CLOCK_WINDOW_MS: u64 = 24 * 60 * 60 * 1000;
const RESEND_MS: u64 = 30 * 60 * 1000;
const UNSUPPORTED_MS: u64 = 60 * 60 * 1000;
const RETRY_FIRST_MS: u64 = 30 * 1000;
const RETRY_MAX_MS: u64 = 15 * 60 * 1000;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Pending {
    id: String,
    envelope: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    mirror: bool,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Message {
    id: String,
    text: String,
    #[serde(
        default,
        deserialize_with = "straps_message_client::present_string",
        skip_serializing_if = "Option::is_none"
    )]
    reply_to: Option<String>,
    #[serde(
        default,
        deserialize_with = "straps_message_client::present_string",
        skip_serializing_if = "Option::is_none"
    )]
    from: Option<String>,
    #[serde(
        default,
        deserialize_with = "straps_message_client::present_string",
        skip_serializing_if = "Option::is_none"
    )]
    thread_id: Option<String>,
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
    thread_id: String,
    title: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Instance {
    id: String,
    pid: i32,
    #[serde(
        default,
        deserialize_with = "straps_message_client::present_u64",
        skip_serializing_if = "Option::is_none"
    )]
    start: Option<u64>,
    sessions: Vec<Session>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    mirror: bool,
}

fn is_zero(value: &u64) -> bool {
    *value == 0
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct State {
    pairing: Pairing,
    reservations: u64,
    pending: Vec<Pending>,
    inbox: Vec<Message>,
    #[serde(default, skip_serializing_if = "is_zero")]
    app_seq: u64,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    deliveries: BTreeMap<String, Delivery>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    instances: Vec<Instance>,
    #[serde(default, skip_serializing_if = "is_zero")]
    stale_seq: u64,
    #[serde(
        default,
        deserialize_with = "straps_message_client::present_string",
        skip_serializing_if = "Option::is_none"
    )]
    stale_seq_last: Option<String>,
    #[serde(default, skip_serializing_if = "is_zero")]
    pruned_new: u64,
    #[serde(
        default,
        deserialize_with = "straps_message_client::present_string",
        skip_serializing_if = "Option::is_none"
    )]
    roster_digest: Option<String>,
    #[serde(default, skip_serializing_if = "is_zero")]
    roster_sent_ms: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    roster_unsupported_ms: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    roster_failures: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    roster_retry_ms: u64,
}

impl State {
    fn new(pairing: Pairing) -> Self {
        Self {
            pairing,
            reservations: 0,
            pending: Vec::new(),
            inbox: Vec::new(),
            app_seq: 0,
            deliveries: BTreeMap::new(),
            instances: Vec::new(),
            stale_seq: 0,
            stale_seq_last: None,
            pruned_new: 0,
            roster_digest: None,
            roster_sent_ms: 0,
            roster_unsupported_ms: 0,
            roster_failures: 0,
            roster_retry_ms: 0,
        }
    }

    fn validate(&self) -> Result<()> {
        if self.reservations > LIMIT
            || self.pending.len() > RECORD_LIMIT
            || self.inbox.len() > RECORD_LIMIT
            || self.app_seq > MAX_SEQ
            || self.instances.len() > MAX_INSTANCES
            || self
                .instances
                .iter()
                .any(|i| !i.mirror && i.sessions.len() > MAX_SESSIONS)
        {
            return Err("state exceeds count bound".into());
        }
        let mut instance_ids = HashSet::new();
        for instance in &self.instances {
            let mut threads = HashSet::new();
            if !valid_hex(&instance.id, 32)
                || !instance_ids.insert(&instance.id)
                || instance.pid < 1
                || instance.sessions.iter().any(|session| {
                    !valid_hex(&session.thread_id, 32)
                        || !valid_title(&session.title)
                        || !threads.insert(&session.thread_id)
                })
            {
                return Err("invalid saved instance".into());
            }
        }
        if self
            .stale_seq_last
            .as_ref()
            .is_some_and(|id| !valid_hex(id, 32))
            || self
                .roster_digest
                .as_ref()
                .is_some_and(|digest| !valid_hex(digest, 64))
            || self
                .deliveries
                .values()
                .any(|delivery| delivery.sent_at > MAX_SENT_AT)
        {
            return Err("invalid saved session state".into());
        }
        let session_ids: HashSet<&String> = self
            .inbox
            .iter()
            .filter(|m| m.thread_id.is_some() && m.from.is_none())
            .map(|m| &m.id)
            .collect();
        if session_ids.len() != self.deliveries.len()
            || !self.deliveries.keys().all(|id| session_ids.contains(id))
        {
            return Err("saved deliveries do not match the inbox".into());
        }
        if self.pairing.role == "app"
            && (self.app_seq != 0
                || !self.deliveries.is_empty()
                || !self.instances.is_empty()
                || self.stale_seq != 0
                || self.stale_seq_last.is_some()
                || self.pruned_new != 0
                || self.roster_digest.is_some()
                || self.roster_sent_ms != 0
                || self.roster_unsupported_ms != 0
                || self.roster_failures != 0
                || self.roster_retry_ms != 0)
        {
            return Err("app state holds editor fields".into());
        }
        Ok(())
    }
}

struct Store {
    dir: PathBuf,
    _lock: File,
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
        let path = self.dir.join("state.json");
        private(&path, false)?;
        let mut bytes = Vec::new();
        OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(path)?
            .take(STATE_LIMIT + 1)
            .read_to_end(&mut bytes)?;
        if bytes.len() as u64 > STATE_LIMIT {
            return Err("state exceeds size bound".into());
        }
        let state: State = serde_json::from_slice(&bytes)?;
        state.pairing.validate()?;
        state.validate()?;
        Ok(state)
    }

    fn save(&self, state: &State) -> Result<()> {
        let bytes = serde_json::to_vec(state)?;
        if bytes.len() as u64 > STATE_LIMIT {
            return Err("state exceeds size bound".into());
        }
        let temp = self.dir.join(format!(".state-{}", random(16)?));
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&temp)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        fs::rename(&temp, self.dir.join("state.json"))?;
        self.sync_dir()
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

struct Head {
    id: String,
    ack: String,
    envelope: String,
}

trait Relay {
    fn put(&mut self, pending: &Pending) -> Result<()>;
    fn peek(&mut self) -> Result<Option<Head>>;
    fn ack(&mut self, token: &str) -> Result<()>;
    fn put_latest(&mut self, id: &str, envelope: &str) -> Result<u16>;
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

fn load_pairing(dir: &Path) -> Result<Pairing> {
    Ok(Store::open(dir)?.load()?.pairing)
}

fn header(response: &reqwest::blocking::Response, name: &str) -> Result<String> {
    let mut values = response.headers().get_all(name).iter();
    let value = values.next().ok_or("missing relay header")?.to_str()?;
    if values.next().is_some() {
        return Err("duplicate relay header".into());
    }
    Ok(value.into())
}

impl Relay for Http {
    fn put(&mut self, pending: &Pending) -> Result<()> {
        let status = self
            .client
            .post(format!("{}/{}", self.url(true), pending.id))
            .bearer_auth(&self.pairing.send.token)
            .header("content-type", "application/octet-stream")
            .body(pending.envelope.clone())
            .send()
            .map_err(reqwest::Error::without_url)?
            .status()
            .as_u16();
        if matches!(status, 201 | 204) {
            Ok(())
        } else {
            Err(format!("relay send returned {status}; saved for retry").into())
        }
    }

    fn peek(&mut self) -> Result<Option<Head>> {
        let response = self
            .client
            .get(self.url(false))
            .bearer_auth(&self.pairing.receive.token)
            .send()
            .map_err(reqwest::Error::without_url)?;
        if response.status().as_u16() == 204 {
            return Ok(None);
        }
        if response.status().as_u16() != 200 {
            return Err(format!("relay receive returned {}", response.status().as_u16()).into());
        }
        let id = header(&response, "message-id")?;
        let ack = header(&response, "ack-token")?;
        if !valid_hex(&id, 32)
            || !valid_hex(&ack, 32)
            || header(&response, "content-type")? != "application/octet-stream"
        {
            return Err("invalid relay headers; head left queued".into());
        }
        let mut bytes = Vec::new();
        response
            .take((MAX_WIRE + 1) as u64)
            .read_to_end(&mut bytes)?;
        if bytes.len() > MAX_WIRE {
            return Err("oversized relay head left queued".into());
        }
        Ok(Some(Head {
            id,
            ack,
            envelope: String::from_utf8(bytes)?,
        }))
    }

    fn put_latest(&mut self, id: &str, envelope: &str) -> Result<u16> {
        Ok(self
            .client
            .put(format!("{}/latest", self.url(true)))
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
struct SendInput {
    text: String,
    #[serde(default, deserialize_with = "straps_message_client::present_string")]
    reply_to: Option<String>,
    #[serde(default, deserialize_with = "straps_message_client::present_string")]
    from: Option<String>,
    #[serde(default, deserialize_with = "straps_message_client::present_string")]
    thread_id: Option<String>,
}

fn session_message(payload: &Payload) -> bool {
    payload.thread_id.is_some() && payload.from.is_none()
}

fn mirror_event(payload: &Payload) -> bool {
    payload.from.is_some() && payload.thread_id.is_some() && payload.text.starts_with("STRAPS/1 ")
}
fn send_input(bytes: &[u8], cmd: &str, pairing: &Pairing) -> Result<Payload> {
    let input: SendInput = serde_json::from_slice(bytes)?;
    let payload = Payload {
        text: input.text,
        reply_to: input.reply_to,
        from: input.from,
        thread_id: input.thread_id,
        seq: None,
        sent_at: None,
    };
    if cmd == "send-mirror" {
        if pairing.role != "editor" || !mirror_event(&payload) {
            return Err("send-mirror requires an editor v3 STRAPS/1 event".into());
        }
        payload.validate()?;
        return Ok(payload);
    }
    if mirror_event(&payload) {
        return Err("STRAPS/1 events require send-mirror".into());
    }
    if session_message(&payload) {
        if pairing.role != "app" {
            return Err("thread_id without from requires the app role".into());
        }
        Payload {
            seq: Some(1),
            sent_at: Some(0),
            ..payload.clone()
        }
        .validate()?;
        return Ok(payload);
    }
    payload.validate()?;
    if payload.from.is_some() && !(cmd == "send-tracked" && pairing.role == "editor") {
        return Err("from requires an editor send-tracked command".into());
    }
    Ok(payload)
}

fn reserve(store: &Store, state: &mut State, payload: &Payload, now_ms: u64) -> Result<usize> {
    let mut payload = payload.clone();
    if session_message(&payload) {
        if !state.pending.is_empty() {
            return Err("a session message requires an empty pending list; run retry first".into());
        }
        payload.seq = Some(state.reservations + 1);
        payload.sent_at = Some(now_ms);
    }
    if state.reservations >= LIMIT || state.pending.len() >= RECORD_LIMIT {
        return Err("send reservation or pending bound reached; provision a new pair".into());
    }
    payload.validate()?;
    state.reservations += 1;
    store.save(state)?;
    let id = random(16)?;
    let envelope = encode(
        &key_from_hex(&state.pairing.send.key)?,
        &state.pairing.context(&id, true),
        &payload,
    )?;
    state.pending.push(Pending {
        id,
        envelope,
        mirror: mirror_event(&payload),
    });
    store.save(state)?;
    Ok(state.pending.len() - 1)
}

fn submit(
    store: &Store,
    state: &mut State,
    relay: &mut impl Relay,
    index: usize,
) -> Result<String> {
    relay.put(&state.pending[index])?;
    remove_sent(store, state, index)
}

fn remove_sent(store: &Store, state: &mut State, index: usize) -> Result<String> {
    let sent = state.pending.remove(index);
    store.save(state)?;
    Ok(sent.id)
}

fn retry(store: &Store, state: &mut State, relay: &mut impl Relay) -> Result<()> {
    while !state.pending.is_empty() {
        submit(store, state, relay, 0)?;
    }
    Ok(())
}

fn retry_mirror(store: &Store, state: &mut State, relay: &mut impl Relay) -> Result<()> {
    let mut index = 0;
    while index < state.pending.len() {
        if state.pending[index].mirror {
            submit(store, state, relay, index)?;
        } else {
            index += 1;
        }
    }
    Ok(())
}
fn send_tracked(
    store: &Store,
    state: &mut State,
    relay: &mut impl Relay,
    index: usize,
) -> Result<serde_json::Value> {
    let id = if state.pending[index].mirror {
        if state.pending[..index].iter().any(|p| p.mirror)
            || relay.put(&state.pending[index]).is_err()
        {
            return Ok(serde_json::json!({"status":"queued","id":state.pending[index].id}));
        }
        remove_sent(store, state, index)?
    } else {
        submit(store, state, relay, index)?
    };
    Ok(serde_json::json!({"status":"sent","id":id}))
}
fn receive(store: &Store, state: &mut State, relay: &mut impl Relay) -> Result<serde_json::Value> {
    let mut sizes: Option<Vec<usize>> = None;
    for _ in 0..RECORD_LIMIT {
        let Some(head) = relay.peek()? else {
            return inbox_page(state, 0);
        };
        let payload = decode(
            &key_from_hex(&state.pairing.receive.key)?,
            &state.pairing.context(&head.id, false),
            &head.envelope,
        )
        .map_err(|_| "invalid relay head left queued")?;
        if state.inbox.iter().any(|message| message.id == head.id) {
            store.sync_dir()?;
        } else if payload.seq.is_some_and(|seq| seq <= state.app_seq) {
            if state.stale_seq_last.as_deref() == Some(head.id.as_str()) {
                store.sync_dir()?;
            } else {
                state.stale_seq += 1;
                state.stale_seq_last = Some(head.id.clone());
                store.save(state)?;
            }
        } else {
            let message = Message {
                id: head.id,
                text: payload.text,
                reply_to: payload.reply_to,
                from: payload.from,
                thread_id: payload.thread_id,
            };
            let size = serde_json::to_vec(&message)?.len() + 1;
            if sizes.is_none() {
                sizes = Some(inbox_sizes(state)?);
            }
            let known = sizes.as_mut().ok_or("inbox sizes missing")?;
            prune(state, known, size);
            if let (Some(seq), Some(sent_at)) = (payload.seq, payload.sent_at) {
                state.deliveries.insert(
                    message.id.clone(),
                    Delivery {
                        sent_at,
                        state: DeliveryState::New,
                    },
                );
                state.app_seq = seq;
            }
            state.inbox.push(message);
            known.push(size);
            store.save(state)?;
        }
        relay.ack(&head.ack)?;
    }
    Err("receive batch bound reached; run receive again".into())
}

fn inbox_sizes(state: &State) -> Result<Vec<usize>> {
    state
        .inbox
        .iter()
        .map(|message| Ok(serde_json::to_vec(message)?.len() + 1))
        .collect()
}

fn prune(state: &mut State, sizes: &mut Vec<usize>, incoming: usize) {
    let mut total: usize = sizes.iter().sum();
    while !state.inbox.is_empty()
        && (state.inbox.len() >= RECORD_LIMIT || total + incoming > INBOX_BUDGET)
    {
        let index = state
            .inbox
            .iter()
            .position(|message| {
                state
                    .deliveries
                    .get(&message.id)
                    .is_none_or(|delivery| delivery.state != DeliveryState::New)
            })
            .unwrap_or_else(|| {
                state.pruned_new += 1;
                0
            });
        let removed = state.inbox.remove(index);
        state.deliveries.remove(&removed.id);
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

fn input() -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    std::io::stdin()
        .take(1024 * 1024 + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > 1024 * 1024 {
        return Err("stdin exceeds 1 MiB".into());
    }
    Ok(bytes)
}

impl Message {
    fn validate(&self, pairing: &Pairing, has_delivery: bool) -> Result<()> {
        if self.text.len() > MAX_TEXT
            || !valid_hex(&self.id, 32)
            || self
                .from
                .as_deref()
                .is_some_and(|s| pairing.role != "app" || !straps_message_client::valid_from(s))
            || self.thread_id.as_deref().is_some_and(|s| {
                !valid_hex(s, 32)
                    || (self.from.is_none() && !(has_delivery && pairing.role == "editor"))
            })
            || self
                .reply_to
                .as_deref()
                .is_some_and(|id| !valid_hex(id, 32))
        {
            return Err("invalid saved inbox record".into());
        }
        Ok(())
    }
}

fn legacy_reply_id(message: &Message) -> Option<&str> {
    message
        .reply_to
        .as_deref()
        .filter(|_| !message.text.starts_with("STRAPS-ANSWER/1 "))
}
fn reply(store: &Store, state: &mut State, id: &str) -> Result<serde_json::Value> {
    let Some(message) = state.inbox.iter().find(|m| {
        legacy_reply_id(m) == Some(id)
            && state
                .deliveries
                .get(&m.id)
                .is_none_or(|delivery| delivery.state != DeliveryState::Delivered)
    }) else {
        return Ok(serde_json::Value::Null);
    };
    let message = message.clone();
    message.validate(&state.pairing, state.deliveries.contains_key(&message.id))?;
    if let Some(delivery) = state.deliveries.get_mut(&message.id)
        && delivery.state != DeliveryState::Answered
    {
        delivery.state = DeliveryState::Answered;
        store.save(state)?;
    }
    Ok(serde_json::to_value(message)?)
}
fn inbox_page(state: &State, offset: usize) -> Result<serde_json::Value> {
    let page: Vec<_> = state
        .inbox
        .iter()
        .rev()
        .skip(offset)
        .take(INBOX_PAGE_SIZE)
        .collect();
    for message in &page {
        message.validate(&state.pairing, state.deliveries.contains_key(&message.id))?;
    }
    Ok(serde_json::to_value(page)?)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SyncInput {
    instance: String,
    pid: i64,
    sessions: Vec<Session>,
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
    if clean.len() > MAX_TITLE {
        let mut end = MAX_TITLE;
        while !clean.is_char_boundary(end) {
            end -= 1;
        }
        clean.truncate(end);
    }
    if clean.trim().is_empty() {
        "Untitled".into()
    } else {
        clean
    }
}

struct Merge {
    kept: Vec<RosterSession>,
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
            if !seen.insert(session.thread_id.clone()) {
                continue;
            }
            if instance.mirror || kept.len() < MAX_SESSIONS {
                owners.insert(session.thread_id.clone(), index);
            }
            if kept.len() < MAX_SESSIONS {
                kept.push(RosterSession {
                    thread_id: session.thread_id.clone(),
                    from: session.title.clone(),
                });
            } else {
                cut.insert(session.thread_id.clone());
            }
        }
    }
    Merge { kept, owners, cut }
}

fn sync(
    store: &Store,
    state: &mut State,
    relay: &mut impl Relay,
    bytes: &[u8],
    now_ms: u64,
    stat: &dyn Fn(i32) -> Option<String>,
) -> Result<serde_json::Value> {
    if state.pairing.role != "editor" {
        return Err("sync requires the editor role".into());
    }
    let input: SyncInput = serde_json::from_slice(bytes)?;
    let pid = i32::try_from(input.pid)
        .ok()
        .filter(|pid| *pid >= 1)
        .ok_or("sync pid must be between 1 and 2147483647")?;
    if !valid_hex(&input.instance, 32) {
        return Err("sync instance must be 32 lowercase hexadecimal characters".into());
    }
    if (!input.mirror && input.sessions.len() > MAX_SESSIONS) || input.waiting.len() > MAX_SESSIONS {
        return Err(format!(
            "sync accepts at most {MAX_SESSIONS} sessions and {MAX_SESSIONS} waiting IDs"
        )
        .into());
    }
    if input.leave && !(input.sessions.is_empty() && input.waiting.is_empty()) {
        return Err("leave requires empty sessions and waiting".into());
    }
    let mut threads = HashSet::new();
    for session in &input.sessions {
        if !valid_hex(&session.thread_id, 32) {
            return Err("sync thread_id must be 32 lowercase hexadecimal characters".into());
        }
        if !threads.insert(session.thread_id.as_str()) {
            return Err("sync sessions repeat a thread_id".into());
        }
    }
    if !input.waiting.iter().all(|id| valid_hex(id, 32)) {
        return Err("sync waiting IDs must be 32 lowercase hexadecimal characters".into());
    }
    let mut instances: Vec<Instance> = state
        .instances
        .iter()
        .filter(|instance| alive(instance, stat))
        .cloned()
        .collect();
    let sessions: Vec<Session> = input
        .sessions
        .iter()
        .map(|session| Session {
            thread_id: session.thread_id.clone(),
            title: clean_title(&session.title),
        })
        .collect();
    let start = stat(pid).as_deref().and_then(start_time);
    let position = instances
        .iter()
        .position(|i| i.id == input.instance)
        .or_else(|| {
            instances
                .iter()
                .position(|i| !input.leave && i.pid == pid && i.start.is_some() && i.start == start)
        });
    if input.leave {
        if let Some(index) = position {
            instances.remove(index);
        }
    } else if let Some(index) = position {
        let instance = &mut instances[index];
        if instance.pid != pid || instance.start.is_none() {
            instance.start = start;
        }
        instance.id = input.instance.clone();
        instance.pid = pid;
        instance.mirror = input.mirror;
        instance.sessions = sessions;
    } else {
        if instances.len() >= MAX_INSTANCES {
            return Err(format!(
                "sync refused: {MAX_INSTANCES} Neovim instances are already registered"
            )
            .into());
        }
        instances.push(Instance {
            id: input.instance.clone(),
            pid,
            start,
            sessions,
            mirror: input.mirror,
        });
    }
    let mut changed = instances != state.instances;
    state.instances = instances;
    let merged = merge(&state.instances);
    let caller = state.instances.iter().position(|i| i.id == input.instance);
    let cut: Vec<String> = caller
        .map(|index| {
            state.instances[index]
                .sessions
                .iter()
                .filter(|s| merged.cut.contains(&s.thread_id))
                .map(|s| s.thread_id.clone())
                .collect()
        })
        .unwrap_or_default();
    let (slot, slot_error) = write_slot(store, state, relay, &merged.kept, now_ms, &mut changed)?;
    let mut output = serde_json::json!({"status":"ok","slot":slot,"cut":cut});
    if let Some(error) = slot_error {
        output["slot_error"] = error.into();
    }
    if changed {
        store.save(state)?;
        changed = false;
    }
    if input.leave {
        return Ok(output);
    }
    let waiting: HashSet<&str> = input.waiting.iter().map(String::as_str).collect();
    let mut deliver = Vec::new();
    let mut undeliverable = Vec::new();
    let mut more = false;
    let mut updates = Vec::new();
    for message in &state.inbox {
        let Some(delivery) = state.deliveries.get(&message.id) else {
            continue;
        };
        if delivery.state != DeliveryState::New
            || legacy_reply_id(message).is_some_and(|id| waiting.contains(id))
        {
            continue;
        }
        let thread = message.thread_id.as_ref().ok_or("invalid saved delivery")?;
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
        message.validate(&state.pairing, true)?;
        match reason {
            Some(reason) => {
                undeliverable.push(serde_json::json!({"record":message,"reason":reason}));
                updates.push((message.id.clone(), DeliveryState::Reported));
            }
            None => {
                deliver.push(serde_json::to_value(message)?);
                updates.push((message.id.clone(), DeliveryState::Delivered));
            }
        }
    }
    for (id, delivery_state) in updates {
        if let Some(delivery) = state.deliveries.get_mut(&id) {
            delivery.state = delivery_state;
            changed = true;
        }
    }
    output["deliver"] = deliver.into();
    output["undeliverable"] = undeliverable.into();
    output["stale_seq"] = state.stale_seq.into();
    output["pruned_new"] = state.pruned_new.into();
    output["more"] = more.into();
    if state.stale_seq != 0 || state.pruned_new != 0 {
        state.stale_seq = 0;
        state.pruned_new = 0;
        changed = true;
    }
    if changed {
        store.save(state)?;
    }
    Ok(output)
}

fn expired_at(stamp: u64, now_ms: u64, window: u64) -> bool {
    stamp > now_ms || now_ms - stamp >= window
}

fn write_slot(
    store: &Store,
    state: &mut State,
    relay: &mut impl Relay,
    kept: &[RosterSession],
    now_ms: u64,
    changed: &mut bool,
) -> Result<(&'static str, Option<String>)> {
    let mut sessions = kept.to_vec();
    sessions.sort_by(|a, b| {
        a.from
            .to_lowercase()
            .cmp(&b.from.to_lowercase())
            .then_with(|| a.from.cmp(&b.from))
            .then_with(|| a.thread_id.cmp(&b.thread_id))
    });
    let digest = hex(&openssl::sha::sha256(&serde_json::to_vec(&sessions)?));
    let roster = Roster {
        sent_at: now_ms,
        sessions,
    };
    let due = state.roster_digest.as_deref() != Some(digest.as_str())
        || expired_at(state.roster_sent_ms, now_ms, RESEND_MS);
    if !due {
        return Ok(("unchanged", None));
    }
    if state.roster_unsupported_ms != 0
        && !expired_at(state.roster_unsupported_ms, now_ms, UNSUPPORTED_MS)
    {
        return Ok(("unsupported", None));
    }
    if state.roster_retry_ms > now_ms && state.roster_retry_ms - now_ms <= RETRY_MAX_MS {
        return Ok(("retrying", None));
    }
    if state.reservations >= LIMIT {
        return Ok(("failed", Some("send reservations exhausted".into())));
    }
    state.reservations += 1;
    store.save(state)?;
    *changed = true;
    let sealed = random(16).and_then(|id| {
        let envelope = encode_roster(
            &key_from_hex(&state.pairing.send.key)?,
            &state.pairing.context(&id, true),
            &roster,
        )?;
        Ok((id, envelope))
    });
    let outcome = match sealed {
        Ok((id, envelope)) => relay
            .put_latest(&id, &envelope)
            .map_err(|error| format!("relay slot write failed: {error}")),
        Err(error) => Err(format!("slot envelope encoding failed: {error}")),
    };
    match outcome {
        Ok(204) => {
            state.roster_digest = Some(digest);
            state.roster_sent_ms = now_ms;
            state.roster_failures = 0;
            state.roster_retry_ms = 0;
            state.roster_unsupported_ms = 0;
            Ok(("sent", None))
        }
        Ok(404 | 405) => {
            state.roster_unsupported_ms = now_ms;
            state.roster_failures = 0;
            state.roster_retry_ms = 0;
            Ok(("unsupported", None))
        }
        failure => {
            state.roster_failures = state.roster_failures.saturating_add(1);
            let shift = state.roster_failures.saturating_sub(1).min(16) as u32;
            let delay = RETRY_FIRST_MS.saturating_mul(1 << shift).min(RETRY_MAX_MS);
            state.roster_retry_ms = now_ms.saturating_add(delay);
            let error = match failure {
                Ok(status) => format!("relay slot write returned {status}"),
                Err(error) => error,
            };
            Ok(("failed", Some(error)))
        }
    }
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
        return Err("usage: straps-message-client --state DIR init|send|send-tracked|send-mirror|retry|retry-mirror|receive|sync|wait|inbox [OFFSET]|reply ID|provision ORIGIN LISTEN|pair ORIGIN LABEL".into());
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
        (
            "init" | "send" | "send-tracked" | "send-mirror" | "retry" | "retry-mirror" | "receive"
            | "sync" | "wait" | "inbox",
            [],
        ) => 0,
        (_, []) => return Err("unknown command".into()),
        _ => return Err("unexpected arguments".into()),
    };
    if cmd == "wait" {
        let ready = Http::new(&load_pairing(Path::new(&args[1]))?)?.wait()?;
        return Ok(serde_json::json!({"status": if ready { "ready" } else { "empty" }}));
    }
    let bytes = if matches!(
        cmd,
        "init" | "send" | "send-tracked" | "send-mirror" | "retry" | "retry-mirror" | "sync"
    ) {
        input()?
    } else {
        Vec::new()
    };
    if matches!(cmd, "retry" | "retry-mirror") && !bytes.is_empty() {
        return Err(format!("{cmd} requires empty stdin").into());
    }
    let store = Store::open(Path::new(&args[1]))?;
    if args[2] == "init" {
        store.init(serde_json::from_slice(&bytes)?)?;
        return Ok(serde_json::json!({"status":"initialized"}));
    }
    let mut state = store.load()?;
    match cmd {
        "inbox" => inbox_page(&state, offset),
        "reply" => reply(&store, &mut state, &args[3]),
        "receive" => {
            let mut http = Http::new(&state.pairing)?;
            receive(&store, &mut state, &mut http)
        }
        "sync" => {
            let mut http = Http::new(&state.pairing)?;
            sync(&store, &mut state, &mut http, &bytes, now_ms()?, &proc_stat)
        }
        _ => {
            if matches!(cmd, "send" | "send-tracked" | "send-mirror") {
                let payload = send_input(&bytes, cmd, &state.pairing)?;
                let index = reserve(&store, &mut state, &payload, now_ms()?)?;
                if cmd != "send" {
                    let mut http = Http::new(&state.pairing)?;
                    return send_tracked(&store, &mut state, &mut http, index);
                }
            }
            let mut http = Http::new(&state.pairing)?;
            if cmd == "retry-mirror" {
                retry_mirror(&store, &mut state, &mut http)?;
            } else {
                retry(&store, &mut state, &mut http)?;
            }
            Ok(serde_json::json!({"status":"sent","pending":state.pending.len()}))
        }
    }
}

fn main() {
    let args: Vec<_> = env::args().skip(1).collect();
    match run(&args) {
        Ok(value) => println!("{value}"),
        Err(error) => {
            eprintln!("straps-message-client: {error}");
            std::process::exit(1);
        }
    }
}
