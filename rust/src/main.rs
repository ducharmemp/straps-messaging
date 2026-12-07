#[cfg(test)]
mod cli_tests;

use fs2::FileExt;
use openssl::{rand::rand_bytes, sha::sha256};
use reqwest::{Url, blocking::Client, redirect::Policy};
use serde::{Deserialize, Serialize};
use std::{
    env,
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    net::SocketAddr,
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    time::Duration,
};
use straps_message_client::{Context, MAX_TEXT, MAX_WIRE, Payload, decode, encode, key_from_hex};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
const LIMIT: u64 = 1 << 20;
const RECORD_LIMIT: usize = 4096;
const INBOX_PAGE_SIZE: usize = 16;
const STATE_LIMIT: u64 = 128 * 1024 * 1024;

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Channel {
    route: String,
    token: String,
    key: String,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Pairing {
    v: u64,
    role: String,
    origin: String,
    pair: String,
    send: Channel,
    receive: Channel,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Pending {
    id: String,
    envelope: String,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Message {
    id: String,
    text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    reply_to: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    from: Option<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct State {
    pairing: Pairing,
    reservations: u64,
    pending: Vec<Pending>,
    inbox: Vec<Message>,
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn random(n: usize) -> Result<String> {
    let mut bytes = vec![0; n];
    rand_bytes(&mut bytes)?;
    Ok(hex(&bytes))
}

fn valid_hex(value: &str, n: usize) -> bool {
    value.len() == n
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn origin(value: &str) -> Result<()> {
    let url = Url::parse(value)?;
    if url.scheme() != "https"
        || url.host_str().is_none()
        || url.origin().ascii_serialization() != value
    {
        return Err(
            "origin must be a canonical HTTPS origin without path, credentials, query or fragment"
                .into(),
        );
    }
    Ok(())
}

impl Pairing {
    fn validate(&self) -> Result<()> {
        origin(&self.origin)?;
        if self.v != 1
            || !matches!(self.role.as_str(), "editor" | "app")
            || !valid_hex(&self.pair, 32)
        {
            return Err("invalid pairing version, role or pair".into());
        }
        for channel in [&self.send, &self.receive] {
            if !valid_hex(&channel.route, 32)
                || !valid_hex(&channel.token, 64)
                || !valid_hex(&channel.key, 64)
            {
                return Err("invalid pairing channel".into());
            }
        }
        if self.send.route == self.receive.route
            || self.send.token == self.receive.token
            || self.send.key == self.receive.key
        {
            return Err("pairing channels must be independent".into());
        }
        Ok(())
    }

    fn context(&self, id: &str, sending: bool) -> Context {
        let editor_sends = (self.role == "editor") == sending;
        Context {
            pair: self.pair.clone(),
            route: if sending {
                &self.send.route
            } else {
                &self.receive.route
            }
            .clone(),
            mid: id.into(),
            direction: if editor_sends {
                "editor-to-app"
            } else {
                "app-to-editor"
            }
            .into(),
        }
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
        if state.reservations > LIMIT
            || state.pending.len() > RECORD_LIMIT
            || state.inbox.len() > RECORD_LIMIT
        {
            return Err("state exceeds count bound".into());
        }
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

    fn init(&self, pairing: Pairing) -> Result<()> {
        pairing.validate()?;
        if self.dir.join("state.json").symlink_metadata().is_ok() {
            return Err("state already initialized; refusing overwrite".into());
        }
        self.save(&State {
            pairing,
            reservations: 0,
            pending: Vec::new(),
            inbox: Vec::new(),
        })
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
}

struct Http {
    client: Client,
    pairing: Pairing,
}

impl Http {
    fn new(pairing: &Pairing) -> Result<Self> {
        let mut builder = Client::builder()
            .redirect(Policy::none())
            .https_only(true)
            .timeout(Duration::from_secs(15));
        if let Some(path) = env::var_os("SSL_CERT_FILE") {
            let pem = fs::read(path)?;
            for cert in reqwest::Certificate::from_pem_bundle(&pem)? {
                builder = builder.add_root_certificate(cert);
            }
        }
        Ok(Self {
            client: builder.build()?,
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

fn send_input(bytes: &[u8], cmd: &str, pairing: &Pairing) -> Result<Payload> {
    let payload: Payload = serde_json::from_slice(bytes)?;
    if payload.from.is_some() && !(cmd == "send-tracked" && pairing.role == "editor") {
        return Err("from requires an editor send-tracked command".into());
    }
    Ok(payload)
}
fn reserve(store: &Store, state: &mut State, payload: &Payload) -> Result<usize> {
    payload.validate()?;
    if state.reservations >= LIMIT || state.pending.len() >= RECORD_LIMIT {
        return Err("send reservation or pending bound reached; provision a new pair".into());
    }
    state.reservations += 1;
    store.save(state)?;
    let id = random(16)?;
    let envelope = encode(
        &key_from_hex(&state.pairing.send.key)?,
        &state.pairing.context(&id, true),
        payload,
    )?;
    state.pending.push(Pending { id, envelope });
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

fn send_tracked(
    store: &Store,
    state: &mut State,
    relay: &mut impl Relay,
    index: usize,
) -> Result<serde_json::Value> {
    let id = submit(store, state, relay, index)?;
    Ok(serde_json::json!({"status":"sent","id":id}))
}
fn receive(store: &Store, state: &mut State, relay: &mut impl Relay) -> Result<serde_json::Value> {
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
        if !state.inbox.iter().any(|message| message.id == head.id) {
            if state.inbox.len() >= RECORD_LIMIT {
                return Err("inbox bound reached; head left queued".into());
            }
            state.inbox.push(Message {
                id: head.id,
                text: payload.text,
                reply_to: payload.reply_to,
                from: payload.from,
            });
            store.save(state)?;
        } else {
            store.sync_dir()?;
        }
        relay.ack(&head.ack)?;
    }
    Err("receive batch bound reached; run receive again".into())
}

fn provision(value: &str, listen: &str) -> Result<serde_json::Value> {
    origin(value)?;
    let address: SocketAddr = listen.parse()?;
    if !address.ip().is_loopback() {
        return Err("relay listen must be loopback".into());
    }
    let pair = random(16)?;
    let forward = Channel {
        route: random(16)?,
        token: random(32)?,
        key: random(32)?,
    };
    let backward = Channel {
        route: random(16)?,
        token: random(32)?,
        key: random(32)?,
    };
    let receive_forward = random(32)?;
    let receive_backward = random(32)?;
    let editor = Pairing {
        v: 1,
        role: "editor".into(),
        origin: value.into(),
        pair: pair.clone(),
        send: forward.clone(),
        receive: Channel {
            token: receive_backward.clone(),
            ..backward.clone()
        },
    };
    let app = Pairing {
        v: 1,
        role: "app".into(),
        origin: value.into(),
        pair: pair.clone(),
        send: backward.clone(),
        receive: Channel {
            token: receive_forward.clone(),
            ..forward.clone()
        },
    };
    let digest = |token: &str| -> Result<String> { Ok(hex(&sha256(&key_from_hex(token)?))) };
    Ok(
        serde_json::json!({"editor":editor,"app":app,"relay":{"listen":listen,"routes":[
            {"id":forward.route,"pair":pair,"direction":"editor-to-app","send_sha256":digest(&forward.token)?,"receive_sha256":digest(&receive_forward)?},
            {"id":backward.route,"pair":pair,"direction":"app-to-editor","send_sha256":digest(&backward.token)?,"receive_sha256":digest(&receive_backward)?}
        ]}}),
    )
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
    fn validate(&self, pairing: &Pairing) -> Result<()> {
        if self.text.len() > MAX_TEXT
            || !valid_hex(&self.id, 32)
            || self.from.as_deref().is_some_and(|s| {
                pairing.role != "app" || !straps_message_client::valid_from(s)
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

fn reply(state: &State, id: &str) -> Result<serde_json::Value> {
    let record = state
        .inbox
        .iter()
        .find(|m| m.reply_to.as_deref() == Some(id));
    if let Some(message) = record {
        message.validate(&state.pairing)?;
    }
    Ok(serde_json::to_value(record)?)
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
        message.validate(&state.pairing)?;
    }
    Ok(serde_json::to_value(page)?)
}

fn inbox_offset(value: &str) -> Result<usize> {
    if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err("inbox offset must be an unsigned decimal integer".into());
    }
    value
        .parse()
        .map_err(|_| "inbox offset out of range".into())
}
fn run() -> Result<serde_json::Value> {
    let args: Vec<_> = env::args().skip(1).collect();
    if args.len() < 3 || args[0] != "--state" {
        return Err("usage: straps-message-client --state DIR init|send|send-tracked|retry|receive|inbox [OFFSET]|reply ID|provision ORIGIN LISTEN".into());
    }
    if args[2] == "provision" && args.len() == 5 {
        return provision(&args[3], &args[4]);
    }
    let cmd = args[2].as_str();
    let offset = match (cmd, &args[3..]) {
        ("inbox", [offset]) => inbox_offset(offset)?,
        ("reply", [id]) if valid_hex(id, 32) => 0,
        ("reply", _) => {
            return Err("reply requires one 32-character lowercase hexadecimal ID".into());
        }
        ("init" | "send" | "send-tracked" | "retry" | "receive" | "inbox", []) => 0,
        (_, []) => return Err("unknown command".into()),
        _ => return Err("unexpected arguments".into()),
    };
    let bytes = if matches!(cmd, "init" | "send" | "send-tracked" | "retry") {
        input()?
    } else {
        Vec::new()
    };
    if args[2] == "retry" && !bytes.is_empty() {
        return Err("retry requires empty stdin".into());
    }
    let store = Store::open(Path::new(&args[1]))?;
    if args[2] == "init" {
        store.init(serde_json::from_slice(&bytes)?)?;
        return Ok(serde_json::json!({"status":"initialized"}));
    }
    let mut state = store.load()?;
    match cmd {
        "inbox" => inbox_page(&state, offset),
        "reply" => reply(&state, &args[3]),
        "receive" => {
            let mut http = Http::new(&state.pairing)?;
            receive(&store, &mut state, &mut http)
        }
        _ => {
            if matches!(cmd, "send" | "send-tracked") {
                let payload = send_input(&bytes, cmd, &state.pairing)?;
                let index = reserve(&store, &mut state, &payload)?;
                if cmd == "send-tracked" {
                    let mut http = Http::new(&state.pairing)?;
                    return send_tracked(&store, &mut state, &mut http, index);
                }
            }
            let mut http = Http::new(&state.pairing)?;
            retry(&store, &mut state, &mut http)?;
            Ok(serde_json::json!({"status":"sent","pending":state.pending.len()}))
        }
    }
}

fn main() {
    match run() {
        Ok(value) => println!("{value}"),
        Err(error) => {
            eprintln!("straps-message-client: {error}");
            std::process::exit(1);
        }
    }
}
