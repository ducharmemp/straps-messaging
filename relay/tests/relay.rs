use std::fs::{self, OpenOptions};
use std::net::{SocketAddr, TcpListener};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus};
use std::sync::Barrier;
use std::thread;
use std::time::{Duration, Instant};

use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{ChaCha20Poly1305, Nonce};
use reqwest::blocking::{Client, RequestBuilder, Response};
use reqwest::header::{CACHE_CONTROL, CONTENT_TYPE};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tempfile::TempDir;

const STARTUP_TIMEOUT: Duration = Duration::from_secs(20);
const IO_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_MESSAGES: usize = 64;
const MAX_MESSAGE_BYTES: usize = 64 * 1024;
const MAX_QUEUE_BYTES: usize = 1024 * 1024;

#[track_caller]
fn verify(passed: bool, dimension: &str, detail: std::fmt::Arguments<'_>) {
    let line = std::panic::Location::caller().line();
    if std::env::var_os("STRAPS_RELAY_LIST_CHECKS").is_some() {
        eprintln!("relay-check {line}:{dimension}");
    }
    let counterfactual = std::env::var("STRAPS_RELAY_TEST_COUNTERFACTUAL")
        .is_ok_and(|value| value == format!("{line}:{dimension}"));
    if counterfactual {
        assert!(!passed, "counterfactual {line}:{dimension}: {detail}");
    } else {
        assert!(passed, "{line}:{dimension}: {detail}");
    }
}

macro_rules! check_eq {
    ($actual:expr, $expected:expr $(,)?) => {{
        let (actual, expected) = (&$actual, &$expected);
        verify(
            actual == expected,
            "value",
            format_args!(
                "{}: observed {:?}, expected {:?}",
                stringify!($actual),
                actual,
                expected
            ),
        );
    }};
}

macro_rules! check {
    ($condition:expr $(,)?) => {
        verify(
            $condition,
            "condition",
            format_args!("{}", stringify!($condition)),
        )
    };
}

#[derive(Clone, Copy)]
struct Route {
    id: &'static str,
    pair: &'static str,
    direction: &'static str,
    send: u8,
    receive: u8,
}

impl Route {
    fn config(self) -> Value {
        json!({
            "id": self.id,
            "pair": self.pair,
            "direction": self.direction,
            "send_sha256": hex::encode(Sha256::digest([self.send; 32])),
            "receive_sha256": hex::encode(Sha256::digest([self.receive; 32])),
        })
    }
}

const ROUTES: [Route; 4] = [
    Route {
        id: "00000000000000000000000000000001",
        pair: "00000000000000000000000000000011",
        direction: "editor-to-app",
        send: 0xab,
        receive: 0xac,
    },
    Route {
        id: "00000000000000000000000000000002",
        pair: "00000000000000000000000000000011",
        direction: "app-to-editor",
        send: 0xad,
        receive: 0xae,
    },
    Route {
        id: "00000000000000000000000000000003",
        pair: "00000000000000000000000000000012",
        direction: "editor-to-app",
        send: 0xbc,
        receive: 0xbd,
    },
    Route {
        id: "00000000000000000000000000000004",
        pair: "00000000000000000000000000000012",
        direction: "app-to-editor",
        send: 0xbe,
        receive: 0xbf,
    },
];

fn token(byte: u8) -> String {
    hex::encode([byte; 32])
}

fn id(number: usize) -> String {
    format!("{number:032x}")
}

struct Process {
    child: Child,
    log: PathBuf,
}

impl Process {
    fn spawn(mut command: Command, log: PathBuf) -> Self {
        let output = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log)
            .unwrap();
        let child = command
            .stdout(output.try_clone().unwrap())
            .stderr(output)
            .spawn()
            .unwrap_or_else(|error| panic!("failed to spawn {command:?}: {error}"));
        Self { child, log }
    }

    fn wait_ready(&mut self, mut ready: impl FnMut() -> bool) {
        let deadline = Instant::now() + STARTUP_TIMEOUT;
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                panic!(
                    "child exited during startup with {status}\n{}",
                    self.output()
                );
            }
            if ready() {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "child failed to start\n{}",
                self.output()
            );
            thread::sleep(Duration::from_millis(20));
        }
    }

    fn wait_exit(&mut self) -> ExitStatus {
        let deadline = Instant::now() + STARTUP_TIMEOUT;
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                return status;
            }
            assert!(
                Instant::now() < deadline,
                "child did not exit\n{}",
                self.output()
            );
            thread::sleep(Duration::from_millis(20));
        }
    }

    fn output(&self) -> String {
        fs::read_to_string(&self.log).unwrap_or_default()
    }

    fn stop(&mut self) {
        if self.child.try_wait().unwrap().is_none() {
            self.child.kill().unwrap();
            self.child.wait().unwrap();
        }
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn redis_client(address: SocketAddr) -> redis::Client {
    redis::Client::open(format!("redis://{address}/")).unwrap()
}

fn start_kvrocks(address: SocketAddr, root: &Path) -> Process {
    let data = root.join("db");
    let mut command = Command::new("kvrocks");
    command.args(["--bind", "127.0.0.1", "--port", &address.port().to_string()]);
    command.arg("--dir").arg(&data).arg("--log-dir").arg(&data);
    let mut process = Process::spawn(command, root.join("kvrocks.log"));
    let client = redis_client(address);
    process.wait_ready(|| {
        client
            .get_connection_with_timeout(Duration::from_millis(250))
            .and_then(|mut connection| {
                connection.set_read_timeout(Some(Duration::from_millis(250)))?;
                redis::cmd("PING").query::<String>(&mut connection)
            })
            .is_ok_and(|reply| reply == "PONG")
    });
    process
}

struct Relay {
    client: Client,
    address: SocketAddr,
}

impl Relay {
    fn new(address: SocketAddr) -> Self {
        let client = Client::builder()
            .no_proxy()
            .timeout(IO_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        Self { client, address }
    }

    fn url(&self, route: &str) -> String {
        format!("http://{}/v1/mailboxes/{route}", self.address)
    }

    fn post(
        &self,
        route: &str,
        id: &str,
        body: impl Into<reqwest::blocking::Body>,
    ) -> RequestBuilder {
        self.client
            .post(format!("{}/{id}", self.url(route)))
            .header(CONTENT_TYPE, "application/octet-stream")
            .body(body)
    }

    fn get(&self, route: &str) -> RequestBuilder {
        self.client.get(self.url(route))
    }

    fn delete(&self, route: &str, ack: &str) -> RequestBuilder {
        self.client.delete(self.url(route)).header("ack-token", ack)
    }

    fn submit(&self, route: Route, id: &str, body: impl Into<reqwest::blocking::Body>) -> Response {
        send(self.post(route.id, id, body).bearer_auth(token(route.send)))
    }

    fn receive(&self, route: Route) -> Response {
        send(self.get(route.id).bearer_auth(token(route.receive)))
    }

    fn ack(&self, route: Route, ack: &str) -> Response {
        send(self.delete(route.id, ack).bearer_auth(token(route.receive)))
    }

    fn slot_url(&self, slot: &str, index: &str) -> String {
        format!("http://{}/v1/pairing/{slot}/{index}", self.address)
    }

    fn slot_put(&self, slot: &str, index: &str, body: Vec<u8>) -> Response {
        send(
            self.client
                .put(self.slot_url(slot, index))
                .header(CONTENT_TYPE, "application/octet-stream")
                .body(body),
        )
    }

    fn slot_get(&self, slot: &str, index: &str) -> Response {
        send(self.client.get(self.slot_url(slot, index)))
    }
}

fn send(request: RequestBuilder) -> Response {
    request.send().unwrap()
}

#[track_caller]
fn status(response: Response, expected: u16) -> Response {
    let actual = response.status().as_u16();
    verify(
        actual == expected,
        "status",
        format_args!("{}: observed {actual}, expected {expected}", response.url()),
    );
    let cache = response
        .headers()
        .get(CACHE_CONTROL)
        .and_then(|value| value.to_str().ok());
    let no_store = cache.is_some_and(|value| {
        value
            .split(',')
            .any(|directive| directive.trim().eq_ignore_ascii_case("no-store"))
    });
    verify(
        no_store,
        "no-store",
        format_args!("{}: observed {cache:?}", response.url()),
    );
    response
}

#[track_caller]
fn received(response: Response, id: &str, body: &[u8]) -> (String, Vec<u8>) {
    let response = status(response, 200);
    let actual_id = response
        .headers()
        .get("message-id")
        .and_then(|value| value.to_str().ok());
    verify(
        actual_id == Some(id),
        "message-id",
        format_args!("observed {actual_id:?}, expected {id}"),
    );
    let ack = response
        .headers()
        .get("ack-token")
        .and_then(|value| value.to_str().ok());
    verify(
        ack.is_some_and(|value| !value.is_empty()),
        "ack-token",
        format_args!("observed {ack:?}"),
    );
    let ack = ack.unwrap().to_owned();
    let actual = response.bytes().unwrap().to_vec();
    verify(
        actual == body,
        "body",
        format_args!(
            "received {} bytes, expected {} bytes with identical contents",
            actual.len(),
            body.len()
        ),
    );
    (ack, actual)
}

struct Fixture {
    relay_process: Option<Process>,
    db: Process,
    root: TempDir,
    config: PathBuf,
    relay: Relay,
    db_address: SocketAddr,
    env: Vec<(&'static str, &'static str)>,
}

impl Fixture {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        fs::create_dir(root.path().join("db")).unwrap();
        let db_port = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let relay_port = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let db_address = db_port.local_addr().unwrap();
        let relay = Relay::new(relay_port.local_addr().unwrap());
        drop(db_port);
        let db = start_kvrocks(db_address, root.path());
        let config = root.path().join("relay.json");
        let fixture = Self {
            relay_process: None,
            db,
            root,
            config,
            relay,
            db_address,
            env: Vec::new(),
        };
        fixture.write_config(&fixture.config, &ROUTES);
        fixture
    }

    fn running() -> Self {
        Self::running_with(&[])
    }

    fn running_with(env: &[(&'static str, &'static str)]) -> Self {
        let mut fixture = Self::new();
        fixture.env = env.to_vec();
        let mut init = fixture.command("init", &fixture.config);
        let status = init.wait_exit();
        assert!(
            status.success(),
            "init failed with {status}\n{}",
            init.output()
        );
        fixture.start_relay();
        fixture
    }

    fn write_config(&self, path: &Path, routes: &[Route]) {
        let config = json!({
            "listen": self.relay.address.to_string(),
            "routes": routes.iter().map(|route| route.config()).collect::<Vec<_>>(),
        });
        fs::write(path, serde_json::to_vec(&config).unwrap()).unwrap();
    }

    fn command(&self, mode: &str, config: &Path) -> Process {
        let mut command = Command::new(env!("CARGO_BIN_EXE_straps-relay"));
        command.arg(mode).arg(config).env(
            "STRAPS_RELAY_KVROCKS_URL",
            format!("redis://{}/", self.db_address),
        );
        command.envs(self.env.iter().copied());
        Process::spawn(command, self.root.path().join(format!("relay-{mode}.log")))
    }

    fn start_relay(&mut self) {
        let mut process = self.command("serve", &self.config);
        process.wait_ready(|| {
            self.relay
                .get(ROUTES[0].id)
                .bearer_auth(token(ROUTES[0].receive))
                .timeout(Duration::from_millis(250))
                .send()
                .is_ok_and(|response| matches!(response.status().as_u16(), 200 | 204))
        });
        self.relay_process = Some(process);
    }

    fn stop_relay(&mut self) {
        self.relay_process.take().unwrap().stop();
    }

    fn redis_keys(&self) -> Vec<Vec<u8>> {
        let mut connection = redis_client(self.db_address)
            .get_connection_with_timeout(IO_TIMEOUT)
            .unwrap();
        connection.set_read_timeout(Some(IO_TIMEOUT)).unwrap();
        let mut keys: Vec<Vec<u8>> = redis::cmd("KEYS").arg("*").query(&mut connection).unwrap();
        keys.sort_unstable();
        keys
    }
}

#[test]
fn bearer_credentials_are_scoped_to_route_and_operation() {
    let fixture = Fixture::running();
    let relay = &fixture.relay;
    let [route, reverse, other, _] = ROUTES;
    let message = id(1);
    let body = b"authorized";
    status(relay.submit(route, &message, body.as_slice()), 201);
    let (ack, _) = received(relay.receive(route), &message, body);

    for (send_token, receive_token) in [
        (None, None),
        (Some("bad".to_owned()), Some("bad".to_owned())),
        (
            Some(token(route.send).to_uppercase()),
            Some(token(route.receive).to_uppercase()),
        ),
        (Some(token(0xff)), Some(token(0xff))),
        (Some(token(route.receive)), Some(token(route.send))),
        (Some(token(reverse.send)), Some(token(reverse.receive))),
        (Some(token(other.send)), Some(token(other.receive))),
    ] {
        let authorize = |request: RequestBuilder, credential: &Option<String>| match credential {
            Some(credential) => request.bearer_auth(credential),
            None => request,
        };
        status(
            send(authorize(
                relay.post(route.id, &id(2), "unauthorized"),
                &send_token,
            )),
            401,
        );
        status(send(authorize(relay.get(route.id), &receive_token)), 401);
        status(
            send(authorize(relay.delete(route.id, &ack), &receive_token)),
            401,
        );
    }

    let unknown = Route {
        id: "000000000000000000000000000000ff",
        ..route
    };
    status(relay.submit(unknown, &message, "unknown"), 401);
    status(relay.receive(unknown), 401);
    status(relay.ack(unknown, &ack), 401);
    status(relay.receive(reverse), 204);
    status(relay.receive(other), 204);
    received(relay.receive(route), &message, body);
    status(relay.ack(route, &ack), 204);
    status(relay.receive(route), 204);
}

#[test]
fn encrypted_bytes_survive_restarts_and_backend_outage_returns_503() {
    let mut fixture = Fixture::running();
    let sender = Relay::new(fixture.relay.address);
    let recipient = Relay::new(fixture.relay.address);
    let route = ROUTES[0];
    let message = id(1);
    let plaintext = b"straps endpoint payload\0\xff";
    let key = [0x57; 32];
    let nonce_bytes = [0x81; 12];
    let nonce = Nonce::from_slice(&nonce_bytes);
    let associated_data = format!("{}:{message}", route.id);
    let cipher = ChaCha20Poly1305::new((&key).into());
    let ciphertext = cipher
        .encrypt(
            nonce,
            Payload {
                msg: plaintext,
                aad: associated_data.as_bytes(),
            },
        )
        .unwrap();
    status(sender.submit(route, &message, ciphertext.clone()), 201);

    fixture.stop_relay();
    fixture.start_relay();
    let (before_outage, _) = received(recipient.receive(route), &message, &ciphertext);
    fixture.db.stop();
    status(sender.submit(route, &id(2), "while offline"), 503);
    status(recipient.receive(route), 503);
    status(recipient.ack(route, &before_outage), 503);

    fixture.stop_relay();
    fixture.db = start_kvrocks(fixture.db_address, fixture.root.path());
    fixture.start_relay();
    let (ack, mut wire) = received(recipient.receive(route), &message, &ciphertext);
    let decrypt = |bytes: &[u8]| {
        ChaCha20Poly1305::new((&key).into()).decrypt(
            nonce,
            Payload {
                msg: bytes,
                aad: associated_data.as_bytes(),
            },
        )
    };
    let decrypted = decrypt(&wire).unwrap();
    check_eq!(decrypted.as_slice(), plaintext.as_slice());
    wire[0] ^= 1;
    check!(decrypt(&wire).is_err());
    status(recipient.ack(route, &ack), 204);
    status(recipient.receive(route), 204);
    fixture.stop_relay();
    fixture.start_relay();
    status(recipient.receive(route), 204);
}

#[test]
fn fifo_idempotency_conflicts_and_stale_ack_after_id_reuse() {
    let fixture = Fixture::running();
    let relay = &fixture.relay;
    let route = ROUTES[0];
    let first = id(2);
    let second = id(1);
    status(relay.receive(route), 204);
    status(relay.submit(route, &first, "first"), 201);
    status(relay.submit(route, &second, "second"), 201);
    status(relay.submit(route, &first, "first"), 204);
    status(relay.submit(route, &first, "changed"), 409);

    let (old_ack, _) = received(relay.receive(route), &first, b"first");
    received(relay.receive(route), &first, b"first");
    status(relay.ack(route, &old_ack), 204);
    status(relay.submit(route, &first, "reused"), 201);
    let (second_ack, _) = received(relay.receive(route), &second, b"second");
    status(relay.ack(route, &second_ack), 204);
    let (new_ack, _) = received(relay.receive(route), &first, b"reused");
    check!(old_ack != new_ack);
    status(relay.ack(route, &old_ack), 404);
    received(relay.receive(route), &first, b"reused");
    status(relay.ack(route, &new_ack), 204);
    status(relay.ack(route, &new_ack), 404);
    status(relay.receive(route), 204);
}

#[test]
fn enforces_count_message_size_and_aggregate_bytes_per_mailbox() {
    let fixture = Fixture::running();
    let relay = &fixture.relay;
    let [count_route, bytes_route, _, _] = ROUTES;
    for number in 0..MAX_MESSAGES {
        status(relay.submit(count_route, &id(number), "x"), 201);
    }
    status(relay.submit(count_route, &id(MAX_MESSAGES), "x"), 429);
    status(relay.submit(count_route, &id(0), "x"), 204);
    let (ack, _) = received(relay.receive(count_route), &id(0), b"x");
    status(relay.ack(count_route, &ack), 204);
    status(relay.submit(count_route, &id(MAX_MESSAGES), "x"), 201);

    let exact = vec![0x9a; MAX_MESSAGE_BYTES];
    let oversize = vec![0x9b; MAX_MESSAGE_BYTES + 1];
    let full_count = MAX_QUEUE_BYTES / MAX_MESSAGE_BYTES;
    status(relay.submit(bytes_route, &id(0), oversize), 413);
    status(relay.receive(bytes_route), 204);
    for number in 0..full_count {
        status(relay.submit(bytes_route, &id(number), exact.clone()), 201);
    }
    status(relay.submit(bytes_route, &id(full_count), "x"), 429);
    status(relay.submit(bytes_route, &id(0), exact.clone()), 204);
    let (ack, _) = received(relay.receive(bytes_route), &id(0), &exact);
    status(relay.ack(bytes_route, &ack), 204);
    status(relay.submit(bytes_route, &id(full_count), exact), 201);
    status(relay.submit(bytes_route, &id(full_count + 1), "x"), 429);
}

#[test]
fn concurrent_identical_submits_create_one_message() {
    let fixture = Fixture::running();
    let relay = &fixture.relay;
    let route = ROUTES[0];
    let message = id(1);
    let peers = 8;
    let barrier = Barrier::new(peers);
    let mut statuses = thread::scope(|scope| {
        let handles: Vec<_> = (0..peers)
            .map(|_| {
                scope.spawn(|| {
                    barrier.wait();
                    let response = relay.submit(route, &message, "same body");
                    let code = response.status().as_u16();
                    status(response, if code == 201 { 201 } else { 204 });
                    code
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|handle| handle.join().unwrap())
            .collect::<Vec<_>>()
    });
    statuses.sort_unstable();
    let mut expected = vec![204; peers];
    expected[0] = 201;
    check_eq!(statuses, expected);
    let (ack, _) = received(relay.receive(route), &message, b"same body");
    status(relay.ack(route, &ack), 204);
    status(relay.receive(route), 204);
}

#[test]
fn refuses_missing_or_incomplete_config_and_uninitialized_backend_without_writes() {
    let mut fixture = Fixture::new();
    let before = fixture.redis_keys();
    check!(before.is_empty());
    let mut uninitialized = fixture.command("serve", &fixture.config);
    let failed = uninitialized.wait_exit();
    verify(
        !failed.success(),
        "exit",
        format_args!("serve before init: {failed}\n{}", uninitialized.output()),
    );
    check_eq!(fixture.redis_keys(), before);

    let mut connection = redis_client(fixture.db_address)
        .get_connection_with_timeout(IO_TIMEOUT)
        .unwrap();
    redis::cmd("SET")
        .arg("foreign-key")
        .arg("foreign-value")
        .query::<()>(&mut connection)
        .unwrap();
    let mut nonempty = fixture.command("init", &fixture.config);
    let failed = nonempty.wait_exit();
    verify(
        !failed.success(),
        "exit",
        format_args!("init on nonempty database: {failed}"),
    );
    check_eq!(fixture.redis_keys(), vec![b"foreign-key".to_vec()]);
    redis::cmd("DEL")
        .arg("foreign-key")
        .query::<usize>(&mut connection)
        .unwrap();

    let mut init = fixture.command("init", &fixture.config);
    let initialized = init.wait_exit();
    verify(
        initialized.success(),
        "exit",
        format_args!("init: {initialized}\n{}", init.output()),
    );
    fixture.start_relay();
    let route = ROUTES[2];
    let message = id(1);
    status(
        fixture
            .relay
            .submit(route, &message, "persist across refusal"),
        201,
    );
    fixture.stop_relay();
    let baseline = fixture.redis_keys();
    check!(!baseline.is_empty());

    let missing = fixture.root.path().join("missing.json");
    for mode in ["init", "serve"] {
        let mut child = fixture.command(mode, &missing);
        let failed = child.wait_exit();
        verify(
            !failed.success(),
            "exit",
            format_args!("{mode} with missing config: {failed}\n{}", child.output()),
        );
        check_eq!(fixture.redis_keys(), baseline);
    }
    let omitted = fixture.root.path().join("omitted.json");
    fixture.write_config(&omitted, &ROUTES[..2]);
    let mut child = fixture.command("serve", &omitted);
    let failed = child.wait_exit();
    verify(
        !failed.success(),
        "exit",
        format_args!("serve with omitted routes: {failed}\n{}", child.output()),
    );
    check_eq!(fixture.redis_keys(), baseline);

    fixture.start_relay();
    let (ack, _) = received(
        fixture.relay.receive(route),
        &message,
        b"persist across refusal",
    );
    status(fixture.relay.ack(route, &ack), 204);
    status(fixture.relay.receive(route), 204);
}

fn expires_in(response: &Response) -> Option<u64> {
    response
        .headers()
        .get("slot-expires-in")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse().ok())
}

#[test]
fn slow_pairing_uploads_leave_mailbox_permits() {
    use std::io::Write as _;
    let fixture = Fixture::running_with(&[("STRAPS_RELAY_PAIRING", "1")]);
    let relay = &fixture.relay;
    let mut held = Vec::new();
    let mut hold = |n: u8| {
        let mut stream = std::net::TcpStream::connect(relay.address).unwrap();
        write!(
            stream,
            "PUT /v1/pairing/{n:032x}/1 HTTP/1.1\r\nHost: x\r\nContent-Type: application/octet-stream\r\nContent-Length: 100\r\n\r\n"
        )
        .unwrap();
        held.push(stream);
    };
    for n in 0..7u8 {
        hold(n);
    }
    std::thread::sleep(Duration::from_millis(500));
    status(relay.slot_get(&format!("{:032x}", 99), "1"), 404);
    hold(7);
    std::thread::sleep(Duration::from_millis(500));
    status(relay.receive(ROUTES[0]), 204);
    status(relay.slot_get(&format!("{:032x}", 99), "1"), 503);
    drop(held);
}

#[test]
fn pairing_slots_store_messages_once_for_prefix_holders() {
    let fixture = Fixture::running_with(&[("STRAPS_RELAY_PAIRING", "1")]);
    let relay = &fixture.relay;
    let write = [7u8; 32];
    let digest = Sha256::digest(write).to_vec();
    let slot = id(0x51);
    let first = [digest.clone(), b"m1".to_vec()].concat();
    let created = status(relay.slot_put(&slot, "1", first.clone()), 201);
    check!(expires_in(&created).is_some_and(|seconds| (260..=270).contains(&seconds)));
    status(relay.slot_put(&slot, "1", first), 409);
    let read = status(relay.slot_get(&slot, "1"), 200);
    check!(expires_in(&read).is_some_and(|seconds| (260..=270).contains(&seconds)));
    check_eq!(
        read.headers()
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok()),
        Some("application/octet-stream")
    );
    check_eq!(
        read.headers()
            .get("x-content-type-options")
            .and_then(|value| value.to_str().ok()),
        Some("nosniff")
    );
    check_eq!(read.bytes().unwrap().to_vec(), b"m1".to_vec());
    let empty = status(relay.slot_get(&slot, "2"), 204);
    check!(expires_in(&empty).is_some_and(|seconds| (260..=270).contains(&seconds)));
    let second = [write.to_vec(), b"m2".to_vec()].concat();
    let stored = status(relay.slot_put(&slot, "2", second.clone()), 201);
    check!(expires_in(&stored).is_some_and(|seconds| (260..=270).contains(&seconds)));
    let repeated = status(relay.slot_put(&slot, "2", second), 204);
    check!(expires_in(&repeated).is_some_and(|seconds| (260..=270).contains(&seconds)));
    status(relay.slot_put(&id(0x53), "1", vec![7; 31]), 400);
    status(relay.slot_put(&id(0x54), "1", vec![7; 32]), 400);
    status(
        relay.slot_put(&slot, "2", [write.to_vec(), b"other".to_vec()].concat()),
        409,
    );
    status(
        relay.slot_put(&slot, "3", [[8u8; 32].to_vec(), b"m3".to_vec()].concat()),
        403,
    );
    status(
        relay.slot_put(&slot, "3", [digest.clone(), b"m3".to_vec()].concat()),
        403,
    );
    status(relay.slot_put(&slot, "3", write[..16].to_vec()), 403);
    status(relay.slot_get(&slot, "3"), 204);
    status(
        relay.slot_put(&slot, "4", [write.to_vec(), vec![1; 4097]].concat()),
        413,
    );
    status(
        relay.slot_put(&slot, "4", [write.to_vec(), vec![1; 4096]].concat()),
        201,
    );
    status(
        relay.slot_put(&id(0x52), "2", [write.to_vec(), b"m2".to_vec()].concat()),
        404,
    );
    status(relay.slot_get(&id(0x52), "1"), 404);
    status(relay.slot_get(&slot, "6"), 404);
    status(relay.slot_get(&slot, "0"), 404);
    status(relay.slot_get("NOTHEX", "1"), 404);
    check_eq!(
        send(
            relay
                .client
                .put(relay.slot_url(&id(0x53), "1"))
                .body(b"x".to_vec())
        )
        .status()
        .as_u16(),
        415
    );
    for number in 1..16 {
        status(
            relay.slot_put(
                &id(0x60 + number),
                "1",
                [digest.clone(), b"m".to_vec()].concat(),
            ),
            201,
        );
    }
    status(
        relay.slot_put(&id(0x80), "1", [digest, b"m".to_vec()].concat()),
        429,
    );
}

#[test]
fn stalled_pairing_upload_times_out() {
    use std::io::{Read as _, Write as _};
    let fixture = Fixture::running_with(&[("STRAPS_RELAY_PAIRING", "1")]);
    let mut stream = std::net::TcpStream::connect(fixture.relay.address).unwrap();
    write!(
        stream,
        "PUT /v1/pairing/{:032x}/1 HTTP/1.1\r\nHost: x\r\nContent-Type: application/octet-stream\r\nContent-Length: 100\r\n\r\n",
        7
    )
    .unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let mut head = [0u8; 12];
    stream.read_exact(&mut head).unwrap();
    check_eq!(&head[9..12], b"408");
}

#[test]
fn invalid_pairing_setting_refused_before_backend() {
    let mut fixture = Fixture::new();
    fixture.env = vec![("STRAPS_RELAY_PAIRING", "true")];
    let mut serve = fixture.command("serve", &fixture.config);
    let failed = serve.wait_exit();
    verify(
        !failed.success(),
        "exit",
        format_args!("serve with STRAPS_RELAY_PAIRING=true: {failed}"),
    );
    check!(
        serve
            .output()
            .contains("STRAPS_RELAY_PAIRING must be 1 or unset")
    );
    check!(fixture.redis_keys().is_empty());
}

#[test]
fn pairing_routes_are_absent_when_disabled() {
    let fixture = Fixture::running();
    let relay = &fixture.relay;
    status(relay.slot_put(&id(0x51), "1", vec![0; 40]), 404);
    status(relay.slot_get(&id(0x51), "1"), 404);
}
