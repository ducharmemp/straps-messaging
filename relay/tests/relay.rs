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

    fn get_query(&self, route: &str, query: &str) -> RequestBuilder {
        self.client.get(format!("{}?{query}", self.url(route)))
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

    fn slot_zero_url(&self, route: &str) -> String {
        format!("{}/slots/0", self.url(route))
    }

    fn slot_zero_put(&self, route: &str, message: Option<&str>, body: Vec<u8>) -> RequestBuilder {
        let request = self
            .client
            .put(self.slot_zero_url(route))
            .header(CONTENT_TYPE, "application/octet-stream")
            .body(body);
        match message {
            Some(message) => request.header("message-id", message),
            None => request,
        }
    }

    fn slot_zero_get(&self, route: &str) -> RequestBuilder {
        self.client.get(self.slot_zero_url(route))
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
    status(
        send(
            sender
                .slot_zero_put(route.id, Some(&id(3)), b"x".to_vec())
                .bearer_auth(token(route.send)),
        ),
        503,
    );
    status(
        send(
            recipient
                .slot_zero_get(route.id)
                .bearer_auth(token(route.receive)),
        ),
        503,
    );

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

fn raw_request(relay: &Relay, head: &str) -> std::net::TcpStream {
    use std::io::Write as _;
    let mut stream = std::net::TcpStream::connect(relay.address).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(15)))
        .unwrap();
    stream.write_all(head.as_bytes()).unwrap();
    stream
}

fn raw_get(relay: &Relay, target: &str, bearer: &str) -> std::net::TcpStream {
    raw_request(
        relay,
        &format!("GET {target} HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {bearer}\r\n\r\n"),
    )
}

fn hold_wait(relay: &Relay, route: Route) -> std::net::TcpStream {
    raw_get(
        relay,
        &format!("/v1/mailboxes/{}?wait=8", route.id),
        &token(route.receive),
    )
}

fn raw_response(mut stream: std::net::TcpStream) -> String {
    use std::io::Read as _;
    let mut response = Vec::new();
    let _ = stream.read_to_end(&mut response);
    String::from_utf8_lossy(&response).into_owned()
}

fn raw_status(stream: std::net::TcpStream) -> Option<u16> {
    raw_response(stream).split(' ').nth(1)?.parse().ok()
}

fn wait(relay: &Relay, route: Route, seconds: u8) -> (Response, Duration) {
    let start = Instant::now();
    let response = send(
        relay
            .get_query(route.id, &format!("wait={seconds}"))
            .bearer_auth(token(route.receive)),
    );
    (response, start.elapsed())
}

#[test]
fn wait_returns_message_posted_during_wait() {
    let fixture = Fixture::running();
    let relay = &fixture.relay;
    let route = ROUTES[0];
    let message = id(1);
    let held = hold_wait(relay, route);
    thread::sleep(Duration::from_millis(1000));
    let submitted = Instant::now();
    status(relay.submit(route, &message, b"woken".as_slice()), 201);
    let response = raw_response(held);
    let answered = submitted.elapsed();
    check!(response.starts_with("HTTP/1.1 200 "));
    check!(response.contains(&format!("message-id: {message}\r\n")));
    check!(response.ends_with("\r\n\r\nwoken"));
    check!(answered < Duration::from_secs(3));
}

#[test]
fn wait_on_empty_mailbox_returns_204_after_wait() {
    let fixture = Fixture::running();
    let (response, elapsed) = wait(&fixture.relay, ROUTES[0], 2);
    status(response, 204);
    check!(elapsed >= Duration::from_millis(1900));
    check!(elapsed < Duration::from_millis(4500));
    let (response, elapsed) = wait(&fixture.relay, ROUTES[0], 1);
    status(response, 204);
    check!(elapsed >= Duration::from_millis(900));
    check!(elapsed < Duration::from_millis(3500));
}

#[test]
fn wait_on_nonempty_mailbox_returns_at_once() {
    let fixture = Fixture::running();
    let message = id(1);
    status(fixture.relay.submit(ROUTES[0], &message, "queued"), 201);
    let (response, elapsed) = wait(&fixture.relay, ROUTES[0], 2);
    received(response, &message, b"queued");
    check!(elapsed < Duration::from_millis(1500));
}

#[test]
fn wait_is_scoped_to_route() {
    let fixture = Fixture::running();
    let relay = &fixture.relay;
    let (response, elapsed) = thread::scope(|scope| {
        let waiter = scope.spawn(|| wait(relay, ROUTES[0], 2));
        thread::sleep(Duration::from_millis(500));
        status(relay.submit(ROUTES[2], &id(1), "elsewhere"), 201);
        waiter.join().unwrap()
    });
    status(response, 204);
    check!(elapsed >= Duration::from_millis(1900));
    check!(elapsed < Duration::from_millis(4500));
}

#[test]
fn wait_rejects_bad_values_after_auth() {
    let fixture = Fixture::running();
    let relay = &fixture.relay;
    let route = ROUTES[0];
    for query in [
        "wait=0",
        "wait=9",
        "wait=08",
        "wait=+1",
        "wait=abc",
        "wait=1&wait=1",
        "x=1",
    ] {
        status(
            send(
                relay
                    .get_query(route.id, query)
                    .bearer_auth(token(route.receive)),
            ),
            400,
        );
    }
    let bare = raw_get(
        relay,
        &format!("/v1/mailboxes/{}?", route.id),
        &token(route.receive),
    );
    check_eq!(raw_status(bare), Some(400));
    status(
        send(
            relay
                .get_query(route.id, "wait=abc")
                .bearer_auth(token(0xff)),
        ),
        401,
    );
}

#[test]
fn route_waiter_cap() {
    let fixture = Fixture::running();
    let relay = &fixture.relay;
    let held: Vec<_> = (0..8).map(|_| hold_wait(relay, ROUTES[0])).collect();
    thread::sleep(Duration::from_millis(1000));
    status(wait(relay, ROUTES[0], 1).0, 503);
    status(wait(relay, ROUTES[2], 1).0, 204);
    let statuses: Vec<_> = held.into_iter().map(raw_status).collect();
    check_eq!(statuses, vec![Some(204); 8]);
    status(wait(relay, ROUTES[0], 1).0, 204);
}

#[test]
fn aborted_waiters_release_permits() {
    let fixture = Fixture::running();
    let relay = &fixture.relay;
    let aborted: Vec<_> = (0..8).map(|_| hold_wait(relay, ROUTES[0])).collect();
    thread::sleep(Duration::from_millis(1000));
    drop(aborted);
    thread::sleep(Duration::from_millis(500));
    let held: Vec<_> = (0..8).map(|_| hold_wait(relay, ROUTES[0])).collect();
    thread::sleep(Duration::from_millis(1000));
    status(wait(relay, ROUTES[0], 1).0, 503);
    let statuses: Vec<_> = held.into_iter().map(raw_status).collect();
    check_eq!(statuses, vec![Some(204); 8]);
}

#[test]
fn global_waiter_cap() {
    let leak = |value: String| -> &'static str { Box::leak(value.into_boxed_str()) };
    let mut routes = ROUTES.to_vec();
    for n in 0..14u8 {
        routes.push(Route {
            id: leak(id(5 + usize::from(n))),
            pair: leak(id(0x13 + usize::from(n / 2))),
            direction: if n % 2 == 0 {
                "editor-to-app"
            } else {
                "app-to-editor"
            },
            send: 1 + n * 2,
            receive: 2 + n * 2,
        });
    }
    let mut fixture = Fixture::new();
    fixture.write_config(&fixture.config, &routes);
    let mut init = fixture.command("init", &fixture.config);
    let exit = init.wait_exit();
    assert!(exit.success(), "init failed with {exit}\n{}", init.output());
    fixture.start_relay();
    let relay = &fixture.relay;
    let held: Vec<_> = routes[..8]
        .iter()
        .flat_map(|&route| (0..8).map(move |_| route))
        .map(|route| hold_wait(relay, route))
        .collect();
    thread::sleep(Duration::from_millis(1000));
    let start = Instant::now();
    status(wait(relay, routes[8], 1).0, 503);
    status(relay.receive(routes[0]), 204);
    status(relay.submit(routes[9], &id(1), "still accepted"), 201);
    check!(start.elapsed() < Duration::from_secs(4));
    let statuses: Vec<_> = held.into_iter().map(raw_status).collect();
    check_eq!(statuses, vec![Some(204); 64]);
    status(wait(relay, routes[8], 1).0, 204);
}

#[test]
fn wait_returns_204_when_request_permits_stay_busy() {
    let fixture = Fixture::running();
    let relay = &fixture.relay;
    status(relay.submit(ROUTES[0], &id(99), "queued"), 201);
    let held: Vec<_> = (0..32)
        .map(|n| {
            raw_request(
                relay,
                &format!(
                    "POST /v1/mailboxes/{}/{} HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {}\r\nContent-Type: application/octet-stream\r\nContent-Length: 100\r\n\r\n",
                    ROUTES[1].id,
                    id(n),
                    token(ROUTES[1].send)
                ),
            )
        })
        .collect();
    thread::sleep(Duration::from_millis(1000));
    status(relay.receive(ROUTES[0]), 503);
    let (response, elapsed) = wait(relay, ROUTES[0], 1);
    status(response, 204);
    check!(elapsed >= Duration::from_millis(900));
    check!(elapsed < Duration::from_millis(3000));
    drop(held);
}

#[test]
fn one_submit_wakes_every_waiter_on_the_route() {
    let fixture = Fixture::running();
    let relay = &fixture.relay;
    let first = hold_wait(relay, ROUTES[0]);
    let second = hold_wait(relay, ROUTES[0]);
    thread::sleep(Duration::from_millis(1000));
    let start = Instant::now();
    status(relay.submit(ROUTES[0], &id(1), "for both"), 201);
    let statuses = [raw_status(first), raw_status(second)];
    check_eq!(statuses, [Some(200), Some(200)]);
    check!(start.elapsed() < Duration::from_secs(3));
}

#[track_caller]
fn stored(response: Response, id: &str, body: &[u8]) {
    let response = status(response, 200);
    let actual_id = response
        .headers()
        .get("message-id")
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    verify(
        actual_id.as_deref() == Some(id),
        "message-id",
        format_args!("observed {actual_id:?}, expected {id}"),
    );
    let content = response
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    check_eq!(content.as_deref(), Some("application/octet-stream"));
    check_eq!(response.bytes().unwrap().to_vec(), body.to_vec());
}

#[test]
fn slot_replaces_one_envelope() {
    let fixture = Fixture::running();
    let relay = &fixture.relay;
    let [route, reverse, _, _] = ROUTES;
    let put = |message: Option<&str>, body: Vec<u8>, bearer: &str| {
        send(
            relay
                .slot_zero_put(route.id, message, body)
                .bearer_auth(bearer),
        )
    };
    let get = |bearer: &str| send(relay.slot_zero_get(route.id).bearer_auth(bearer));
    status(get(&token(route.receive)), 204);
    status(
        put(Some(&id(1)), b"first\0".to_vec(), &token(route.send)),
        204,
    );
    stored(get(&token(route.receive)), &id(1), b"first\0");
    status(
        put(Some(&id(2)), b"second".to_vec(), &token(route.send)),
        204,
    );
    stored(get(&token(route.receive)), &id(2), b"second");
    status(relay.receive(route), 204);
    status(
        send(
            relay
                .slot_zero_get(reverse.id)
                .bearer_auth(token(reverse.receive)),
        ),
        204,
    );

    status(put(Some(&id(3)), b"x".to_vec(), &token(route.receive)), 401);
    status(put(Some(&id(3)), b"x".to_vec(), &token(reverse.send)), 401);
    status(
        send(relay.slot_zero_put(route.id, Some(&id(3)), b"x".to_vec())),
        401,
    );
    status(get(&token(route.send)), 401);
    status(send(relay.slot_zero_get(route.id)), 401);
    status(
        send(
            relay
                .slot_zero_get(&id(0))
                .bearer_auth(token(route.receive)),
        ),
        401,
    );
    status(put(None, b"x".to_vec(), &token(route.send)), 400);
    status(put(Some("XYZ"), b"x".to_vec(), &token(route.send)), 400);
    status(
        put(
            Some(&id(3).to_uppercase().replace('0', "A")),
            b"x".to_vec(),
            &token(route.send),
        ),
        400,
    );
    status(put(Some(&id(3)), Vec::new(), &token(route.send)), 400);
    status(
        send(
            relay
                .slot_zero_put(route.id, Some(&id(3)), b"x".to_vec())
                .header("message-id", id(5))
                .bearer_auth(token(route.send)),
        ),
        400,
    );
    status(
        put(
            Some(&id(3)),
            vec![0; MAX_MESSAGE_BYTES + 1],
            &token(route.send),
        ),
        413,
    );
    status(
        send(
            relay
                .client
                .put(relay.slot_zero_url(route.id))
                .header(CONTENT_TYPE, "text/plain")
                .header("message-id", id(3))
                .body("x")
                .bearer_auth(token(route.send)),
        ),
        415,
    );
    status(
        send(
            relay
                .client
                .put(relay.slot_zero_url(route.id))
                .header("message-id", id(3))
                .body("x")
                .bearer_auth(token(route.send)),
        ),
        415,
    );
    status(
        send(
            relay
                .client
                .delete(relay.slot_zero_url(route.id))
                .bearer_auth(token(route.send)),
        ),
        405,
    );
    stored(get(&token(route.receive)), &id(2), b"second");
    let exact = vec![0x5a; MAX_MESSAGE_BYTES];
    status(put(Some(&id(4)), exact.clone(), &token(route.send)), 204);
    stored(get(&token(route.receive)), &id(4), &exact);
    check!(
        fixture
            .redis_keys()
            .iter()
            .any(|key| key == format!("straps-relay:v1:slot:{}:0", route.id).as_bytes())
    );
}

#[test]
fn stalled_slot_upload_times_out() {
    use std::io::Read as _;
    let fixture = Fixture::running();
    let route = ROUTES[0];
    let mut stream = raw_request(
        &fixture.relay,
        &format!(
            "PUT /v1/mailboxes/{}/slots/0 HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {}\r\nMessage-Id: {}\r\nContent-Type: application/octet-stream\r\nContent-Length: 100\r\n\r\n",
            route.id,
            token(route.send),
            id(1)
        ),
    );
    let mut head = [0u8; 12];
    stream.read_exact(&mut head).unwrap();
    check_eq!(&head[9..12], b"408");
}

fn frames(response: Response) -> Vec<(String, String, Vec<u8>)> {
    let response = status(response, 200);
    let content = response
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    check_eq!(content.as_deref(), Some("application/octet-stream"));
    let body = response.bytes().unwrap().to_vec();
    let mut rest = body.as_slice();
    let mut frames = Vec::new();
    while !rest.is_empty() {
        let length = u32::from_be_bytes(rest[64..68].try_into().unwrap()) as usize;
        frames.push((
            String::from_utf8(rest[..32].to_vec()).unwrap(),
            String::from_utf8(rest[32..64].to_vec()).unwrap(),
            rest[68..68 + length].to_vec(),
        ));
        rest = &rest[68 + length..];
    }
    frames
}

fn batch(relay: &Relay, route: Route, query: &str) -> Response {
    send(
        relay
            .get_query(route.id, query)
            .bearer_auth(token(route.receive)),
    )
}

#[test]
fn batch_read_returns_frames_in_order_and_ack_removes_through_the_token() {
    let fixture = Fixture::running();
    let relay = &fixture.relay;
    let route = ROUTES[0];
    status(batch(relay, route, "max=32"), 204);
    for number in 1..=5 {
        status(
            relay.submit(route, &id(number), format!("body {number}")),
            201,
        );
    }
    let all = frames(batch(relay, route, "max=32"));
    check_eq!(
        all.iter()
            .map(|frame| (frame.0.clone(), frame.2.clone()))
            .collect::<Vec<_>>(),
        (1..=5)
            .map(|number| (id(number), format!("body {number}").into_bytes()))
            .collect::<Vec<_>>()
    );
    let two = frames(batch(relay, route, "max=2"));
    check_eq!(two.len(), 2);
    check_eq!(two[1].1, all[1].1);
    let (head_ack, _) = received(relay.receive(route), &id(1), b"body 1");
    check_eq!(head_ack, all[0].1);

    status(relay.ack(route, &all[2].1), 204);
    let rest = frames(batch(relay, route, "max=32"));
    check_eq!(
        rest.iter().map(|frame| frame.0.clone()).collect::<Vec<_>>(),
        vec![id(4), id(5)]
    );
    status(relay.ack(route, &all[1].1), 404);
    check_eq!(frames(batch(relay, route, "max=32")).len(), 2);
    status(relay.ack(route, &rest[1].1), 204);
    status(batch(relay, route, "max=32"), 204);
}

#[test]
fn batch_read_stops_before_one_mebibyte() {
    let fixture = Fixture::running();
    let relay = &fixture.relay;
    let route = ROUTES[0];
    for number in 0..16 {
        status(
            relay.submit(route, &id(number), vec![0x41; MAX_MESSAGE_BYTES]),
            201,
        );
    }
    let read = frames(batch(relay, route, "max=32"));
    check_eq!(read.len(), 15);
    check!(read.iter().map(|frame| frame.2.len() + 68).sum::<usize>() <= MAX_QUEUE_BYTES);
}

#[test]
fn batch_read_waits_and_rejects_bad_queries() {
    let fixture = Fixture::running();
    let relay = &fixture.relay;
    let route = ROUTES[0];
    for query in [
        "max=0",
        "max=33",
        "max=01",
        "max=+1",
        "max=",
        "max=abc",
        "max=1&wait=0",
        "max=1&wait=9",
        "wait=1&max=1",
        "max=1&max=1",
        "max=1&",
    ] {
        status(batch(relay, route, query), 400);
    }
    status(
        send(
            relay
                .get_query(route.id, "max=abc")
                .bearer_auth(token(route.send)),
        ),
        401,
    );
    let start = Instant::now();
    status(batch(relay, route, "max=4&wait=1"), 204);
    check!(start.elapsed() >= Duration::from_millis(900));
    let held = raw_get(
        relay,
        &format!("/v1/mailboxes/{}?max=4&wait=8", route.id),
        &token(route.receive),
    );
    thread::sleep(Duration::from_millis(500));
    let start = Instant::now();
    status(relay.submit(route, &id(1), "late"), 201);
    let response = raw_response(held);
    check!(response.starts_with("HTTP/1.1 200"));
    check!(response.ends_with("late"));
    check!(start.elapsed() < Duration::from_secs(3));
}

fn slot_url(relay: &Relay, route: Route, n: &str) -> String {
    format!("{}/slots/{n}", relay.url(route.id))
}

fn slot_put(relay: &Relay, route: Route, n: &str, message: &str, body: &[u8]) -> Response {
    send(
        relay
            .client
            .put(slot_url(relay, route, n))
            .header(CONTENT_TYPE, "application/octet-stream")
            .header("message-id", message)
            .body(body.to_vec())
            .bearer_auth(token(route.send)),
    )
}

fn slot_get(relay: &Relay, route: Route, n: &str) -> Response {
    send(
        relay
            .client
            .get(slot_url(relay, route, n))
            .bearer_auth(token(route.receive)),
    )
}

fn listing(relay: &Relay, route: Route) -> Value {
    let response = status(
        send(
            relay
                .client
                .get(format!("{}/slots", relay.url(route.id)))
                .bearer_auth(token(route.receive)),
        ),
        200,
    );
    let content = response
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    check_eq!(content.as_deref(), Some("application/json"));
    serde_json::from_slice(&response.bytes().unwrap()).unwrap()
}

#[test]
fn sixteen_slots_are_separate_and_listed_with_age() {
    let fixture = Fixture::running();
    let relay = &fixture.relay;
    let [route, reverse, _, _] = ROUTES;
    check_eq!(listing(relay, route), json!({"slots": []}));
    status(slot_put(relay, route, "15", &id(15), b"last"), 204);
    status(slot_put(relay, route, "2", &id(2), b"two"), 204);
    stored(slot_get(relay, route, "15"), &id(15), b"last");
    stored(slot_get(relay, route, "2"), &id(2), b"two");
    status(slot_get(relay, route, "0"), 204);
    status(slot_get(relay, reverse, "2"), 204);
    check_eq!(listing(relay, reverse), json!({"slots": []}));
    check_eq!(
        listing(relay, route),
        json!({"slots": [{"n": 2, "id": id(2), "age": 0}, {"n": 15, "id": id(15), "age": 0}]})
    );
    for n in ["16", "02", "-1", "a", "255", "256", "+1"] {
        status(slot_put(relay, route, n, &id(1), b"x"), 404);
        status(slot_get(relay, route, n), 404);
    }
    status(
        send(
            relay
                .client
                .get(format!("{}/slots", relay.url(route.id)))
                .bearer_auth(token(route.send)),
        ),
        401,
    );
    status(
        send(relay.client.get(format!("{}/slots", relay.url(route.id)))),
        401,
    );
    status(relay.receive(route), 204);
}

#[test]
fn identical_slot_write_resets_age() {
    let fixture = Fixture::running();
    let relay = &fixture.relay;
    let route = ROUTES[0];
    status(slot_put(relay, route, "1", &id(1), b"same"), 204);
    thread::sleep(Duration::from_millis(2100));
    let age = |value: Value| value["slots"][0]["age"].as_u64().unwrap();
    check!(age(listing(relay, route)) >= 2);
    status(slot_put(relay, route, "1", &id(1), b"same"), 204);
    check!(age(listing(relay, route)) < 2);
    stored(slot_get(relay, route, "1"), &id(1), b"same");
}
