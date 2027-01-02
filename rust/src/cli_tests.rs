use super::*;

mod live_tests;

use serde_json::{Value, json};
use std::{
    cell::Cell,
    collections::VecDeque,
    process::{Command, Stdio},
};
use straps_message_client::{MAX_TEXT, data_budget, decode_section};

struct Temp(PathBuf);
impl Temp {
    fn new() -> Self {
        Self(env::temp_dir().join(format!("straps-cli-test-{}", random(16).unwrap())))
    }
}
impl Drop for Temp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn pairings() -> (Pairing, Pairing) {
    let value = provision("https://example.com", "127.0.0.1:8080").unwrap();
    (
        serde_json::from_value(value["editor"].clone()).unwrap(),
        serde_json::from_value(value["app"].clone()).unwrap(),
    )
}

fn check(name: &str, value: bool) {
    let inverted = env::var("STRAPS_CLI_INVERT").ok().as_deref() == Some(name);
    assert!(value != inverted, "{name}");
}

struct Fake {
    queue: VecDeque<Head>,
    puts: Vec<(String, String)>,
    accepted: Vec<(String, String)>,
    put_limit: usize,
    put_down: bool,
    slot_puts: Vec<(u64, String, String)>,
    slot_status: VecDeque<Result<u16>>,
    slot_answer: u16,
    reserved_at_slot_put: Vec<u64>,
    saved_before_put: bool,
    acks: Vec<String>,
    fail_ack: bool,
    batch_down: bool,
    committed_before_ack: bool,
    order: Vec<&'static str>,
    store: PathBuf,
}
impl Fake {
    fn new(store: &Store) -> Self {
        Self {
            queue: VecDeque::new(),
            puts: vec![],
            accepted: vec![],
            put_limit: usize::MAX,
            put_down: false,
            slot_puts: vec![],
            slot_status: VecDeque::new(),
            slot_answer: 204,
            reserved_at_slot_put: vec![],
            saved_before_put: true,
            acks: vec![],
            fail_ack: false,
            batch_down: false,
            committed_before_ack: true,
            order: vec![],
            store: store.dir.clone(),
        }
    }

    fn saved(&self) -> Result<State> {
        Ok(serde_json::from_slice(&fs::read(
            self.store.join("state.json"),
        )?)?)
    }
}
impl Relay for Fake {
    fn put(&mut self, value: &Pending) -> Result<u16> {
        self.order.push("put");
        self.saved_before_put &= self
            .saved()?
            .pending
            .iter()
            .any(|pending| pending.id == value.id && pending.envelope == value.envelope);
        self.puts.push((value.id.clone(), value.envelope.clone()));
        if self.puts.len() > self.put_limit {
            return if self.put_down {
                Err("test send failure".into())
            } else {
                Ok(429)
            };
        }
        self.accepted
            .push((value.id.clone(), value.envelope.clone()));
        Ok(201)
    }
    fn batch(&mut self) -> Result<Vec<Head>> {
        if self.batch_down {
            return Err("test receive failure".into());
        }
        Ok(self.queue.iter().take(MAX_BATCH).cloned().collect())
    }
    fn ack(&mut self, token: &str) -> Result<()> {
        self.acks.push(token.into());
        let position = self
            .queue
            .iter()
            .position(|head| head.ack == token)
            .ok_or("unknown test token")?;
        let saved = self.saved()?;
        self.committed_before_ack &= self
            .queue
            .iter()
            .take(position + 1)
            .all(|head| saved.batch.contains(&head.id));
        if self.fail_ack {
            return Err("test ack failure".into());
        }
        self.queue.drain(..=position);
        Ok(())
    }
    fn put_slot(&mut self, n: u64, id: &str, envelope: &str) -> Result<u16> {
        self.order.push("slot");
        let saved = self.saved()?;
        self.reserved_at_slot_put.push(saved.reservations);
        self.saved_before_put &= saved
            .slots
            .values()
            .any(|slot| slot.n == n && slot.id == id && slot.envelope == envelope);
        self.slot_puts.push((n, id.into(), envelope.into()));
        self.slot_status.pop_front().unwrap_or(Ok(self.slot_answer))
    }
}

struct FailingStore<'a> {
    store: &'a Store,
    saves: Cell<usize>,
    fail_at: usize,
}
impl Save for FailingStore<'_> {
    fn save(&self, state: &State) -> Result<()> {
        self.saves.set(self.saves.get() + 1);
        if self.saves.get() == self.fail_at {
            return Err("test save failure".into());
        }
        self.store.save(state)
    }
}

const HOUR: u64 = 60 * 60 * 1000;
const NOW: u64 = 1_800_000_000_000;

fn thread(n: u32) -> String {
    format!("{n:032x}")
}

fn instance(n: u32) -> String {
    format!("{:032x}", 0xabc000 + n)
}

fn rid(n: u32) -> String {
    format!("{:032x}", 0x5000_0000 + n)
}

fn own_pid() -> i64 {
    i64::from(std::process::id())
}

fn no_stat(_: i32) -> Option<String> {
    None
}

fn dead_pid() -> i32 {
    let mut child = Command::new("true").spawn().unwrap();
    let pid = child.id() as i32;
    child.wait().unwrap();
    pid
}

fn session(n: u32) -> Value {
    json!({"thread":thread(n),"title":"title","status":"idle","as_of":NOW})
}

fn registration(id: &str, sessions: Vec<Value>) -> Value {
    json!({"instance":id,"pid":own_pid(),"sessions":sessions})
}

fn send_record(n: u32, thread_number: u32, text: &str) -> Value {
    json!({"type":"session.send","id":rid(n),"thread":thread(thread_number),"at":NOW,"body":{"text":text}})
}

fn note_reply(n: u32, reply: &str) -> Value {
    json!({"type":"note.reply","id":rid(n),"at":NOW,"body":{"text":"answer","reply":reply}})
}

fn large(n: u32) -> Value {
    json!({"type":"org.large","id":rid(n),"at":NOW,"body":{"text":"x".repeat(100_000)}})
}

fn inputs_to_app() -> Vec<Value> {
    vec![
        json!({"type":"session.info","thread":thread(1),"body":{"title":"t"}}),
        json!({"type":"session.message","thread":thread(1),"body":{"role":"user","text":"x"}}),
        json!({"type":"session.prompt","thread":thread(1),"body":{"request":rid(9),"kind":"question","text":"q","choices":[],"free":true}}),
        json!({"type":"session.closed","thread":thread(1),"body":{"request":rid(9),"text":"done"}}),
        json!({"type":"note","body":{"text":"x"}}),
    ]
}

fn inputs_to_editor() -> Vec<Value> {
    vec![
        json!({"type":"session.send","thread":thread(1),"body":{"text":"x"}}),
        json!({"type":"session.answer","thread":thread(1),"body":{"request":rid(9),"index":1}}),
        json!({"type":"note.reply","body":{"text":"x","reply":rid(8)}}),
    ]
}

fn ids(value: &Value, key: &str) -> Vec<String> {
    value[key]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| {
            entry.get("record").unwrap_or(entry)["id"]
                .as_str()
                .unwrap()
                .to_owned()
        })
        .collect()
}

fn write_state(store: &Store, value: &Value) {
    let path = store.dir.join("state.json");
    let _ = fs::remove_file(&path);
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)
        .unwrap()
        .write_all(&serde_json::to_vec(value).unwrap())
        .unwrap();
}

fn state_file(store: &Store) -> Value {
    serde_json::from_slice(&fs::read(store.dir.join("state.json")).unwrap()).unwrap()
}

struct Side {
    temp: Temp,
    store: Store,
    state: State,
    peer: Pairing,
    fake: Fake,
    envelopes: u32,
}

fn side(editor_role: bool) -> Side {
    let temp = Temp::new();
    let store = Store::open(&temp.0).unwrap();
    let (editor, app) = pairings();
    let (own, peer) = if editor_role {
        (editor, app)
    } else {
        (app, editor)
    };
    store.init(own).unwrap();
    let state = store.load().unwrap();
    let fake = Fake::new(&store);
    Side {
        temp,
        store,
        state,
        peer,
        fake,
        envelopes: 0,
    }
}

fn editor() -> Side {
    side(true)
}

fn app() -> Side {
    side(false)
}

impl Side {
    fn head(&mut self, chunk: &Chunk) -> Head {
        self.envelopes += 1;
        let id = format!("{:032x}", 0xe000_0000u32 + self.envelopes);
        Head {
            envelope: encode_chunk(
                &key_from_hex(&self.peer.send.key).unwrap(),
                &self.peer.context(&id, true),
                chunk,
            )
            .unwrap()
            .into_bytes(),
            ack: id.clone(),
            id,
        }
    }

    fn push_chunk(&mut self, chunk: &Chunk) -> Head {
        let head = self.head(chunk);
        self.fake.queue.push_back(head.clone());
        head
    }

    fn push(&mut self, seq: u64, sent_at: u64, list: &[Value]) -> Vec<Head> {
        let mut heads = Vec::new();
        for parts in pack(list).unwrap() {
            let total = parts.len() as u64;
            for (index, data) in parts.into_iter().enumerate() {
                heads.push(self.push_chunk(&Chunk {
                    seq: seq + heads.len() as u64,
                    sent_at,
                    stream: format!("{:032x}", 0x5700_0000 + seq),
                    part: index as u64 + 1,
                    total,
                    data,
                }));
            }
        }
        heads
    }

    fn reload(&mut self) {
        self.state = self.store.load().unwrap();
    }

    fn receive(&mut self) -> Value {
        let page = receive(&self.store, &mut self.state, &mut self.fake).unwrap();
        self.reload();
        page
    }

    fn receive_fails(&mut self) -> bool {
        let failed = receive(&self.store, &mut self.state, &mut self.fake).is_err();
        self.reload();
        failed
    }

    fn send(&mut self, input: Value, now: u64) -> Result<Value> {
        let bytes = serde_json::to_vec(&input).unwrap();
        let result = send(&self.store, &mut self.state, &mut self.fake, &bytes, now);
        self.reload();
        result
    }

    fn submit(&mut self) -> Result<()> {
        let result = submit(&self.store, &mut self.state, &mut self.fake, NOW);
        self.reload();
        match result?.error() {
            Some(error) => Err(error.into()),
            None => Ok(()),
        }
    }

    fn send_failing_save(&mut self, input: &Value, fail_at: usize) -> (Result<Value>, usize) {
        let failing = FailingStore {
            store: &self.store,
            saves: Cell::new(0),
            fail_at,
        };
        let bytes = serde_json::to_vec(input).unwrap();
        let result = send(&failing, &mut self.state, &mut self.fake, &bytes, NOW);
        let saves = failing.saves.get();
        self.reload();
        (result, saves)
    }

    fn reply(&mut self, id: &str) -> Value {
        let found = reply(&self.store, &mut self.state, id).unwrap();
        self.reload();
        found
    }

    fn sync_with(
        &mut self,
        input: Value,
        now: u64,
        stat: &dyn Fn(i32) -> Option<String>,
    ) -> Result<Value> {
        let bytes = serde_json::to_vec(&input).unwrap();
        let local = Local {
            now_ms: now,
            host: "testhost",
            stat,
            system: json!({"cores":1}),
            lease_ms: None,
        };
        let result = sync(&self.store, &mut self.state, &mut self.fake, &bytes, &local);
        self.reload();
        result
    }

    fn sync(&mut self, id: &str, threads: &[String], now: u64) -> Value {
        let sessions = threads
            .iter()
            .map(|t| json!({"thread":t,"title":"title","status":"idle","as_of":NOW}))
            .collect();
        self.sync_with(registration(id, sessions), now, &no_stat)
            .unwrap()
    }

    fn refused(&mut self, input: Value) -> bool {
        self.sync_with(input, NOW, &no_stat).is_err()
    }

    fn save(&mut self) {
        self.store.save(&self.state).unwrap();
    }

    fn decoded(&self, id: &str, envelope: &str) -> Chunk {
        decode_chunk(
            &key_from_hex(&self.peer.receive.key).unwrap(),
            &self.peer.context(id, false),
            envelope,
        )
        .unwrap()
    }

    fn sent_chunks(&self) -> Vec<Chunk> {
        self.fake
            .accepted
            .iter()
            .map(|(id, envelope)| self.decoded(id, envelope))
            .collect()
    }

    fn pending_seqs(&self) -> Vec<u64> {
        self.state
            .pending
            .iter()
            .map(|pending| self.decoded(&pending.id, &pending.envelope).seq)
            .collect()
    }

    fn section(&self, name: &str) -> Section {
        self.fake
            .slot_puts
            .iter()
            .rev()
            .map(|(_, id, envelope)| {
                decode_section(
                    &key_from_hex(&self.peer.receive.key).unwrap(),
                    &self.peer.context(id, false),
                    envelope,
                )
                .unwrap()
            })
            .find(|section| section.name == name)
            .unwrap()
    }

    fn items(&self) -> Vec<Value> {
        self.section("sessions").body["items"]
            .as_array()
            .unwrap()
            .clone()
    }

    fn delivery_state(&self, id: &str) -> Option<DeliveryState> {
        self.state.deliveries.get(id).map(|delivery| delivery.state)
    }

    fn inbox_ids(&self) -> Vec<String> {
        self.state
            .inbox
            .iter()
            .map(|record| record_id(record).to_owned())
            .collect()
    }
}

#[test]
fn lifecycle() {
    let mut e = editor();
    check("no-overwrite", e.store.init(e.peer.clone()).is_err());
    check(
        "directory-private",
        fs::metadata(&e.temp.0).unwrap().mode() & 0o077 == 0,
    );
    check(
        "file-private",
        fs::metadata(e.temp.0.join("state.json")).unwrap().mode() & 0o077 == 0,
    );
    let initial = state_file(&e.store);
    check("state-version", initial["version"] == 6);
    check(
        "state-initial-members",
        initial
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect::<Vec<_>>()
            == ["version", "pairing", "reservations", "pending", "inbox"],
    );
    e.fake.put_limit = 0;
    let queued = e
        .send(json!([{"type":"note","body":{"text":"message"}}]), NOW)
        .unwrap();
    check(
        "send-queued-status",
        queued["status"] == "queued"
            && queued["pending"] == 1
            && queued["error"] == "relay send returned 429; saved for retry"
            && queued["ids"].as_array().unwrap().len() == 1,
    );
    check(
        "reservation-durable",
        e.store.load().unwrap().reservations == 1,
    );
    check(
        "pending-durable",
        e.store.load().unwrap().pending.len() == 1,
    );
    check(
        "envelope-saved-before-put",
        e.fake.saved_before_put && e.fake.puts.len() == 1,
    );
    check(
        "retry-failure",
        e.submit().is_err() && e.state.pending.len() == 1,
    );
    e.fake.put_limit = usize::MAX;
    e.submit().unwrap();
    check(
        "exact-retry",
        e.fake.puts.len() == 3
            && e.fake.puts[0] == e.fake.puts[2]
            && e.fake.puts[0] == e.fake.puts[1],
    );
    check(
        "pending-removed",
        e.store.load().unwrap().pending.is_empty(),
    );
    let chunks = e.sent_chunks();
    check(
        "chunk-shape",
        chunks.len() == 1
            && chunks[0].seq == 1
            && chunks[0].sent_at == NOW
            && chunks[0].part == 1
            && chunks[0].total == 1
            && valid_hex(&chunks[0].stream, 32),
    );
    let list = records(&chunks[0].data).unwrap();
    check(
        "chunk-record",
        list.len() == 1
            && list[0]
                == json!({"type":"note","id":queued["ids"][0],"at":NOW,"body":{"text":"message"}}),
    );
    let sent = e
        .send(json!([{"type":"note","body":{"text":"second"}}]), NOW + 1)
        .unwrap();
    check(
        "send-sent-status",
        sent.as_object().unwrap().len() == 3
            && sent["status"] == "sent"
            && sent["pending"] == 0
            && sent["ids"].as_array().unwrap().len() == 1,
    );
    e.state.reservations = LIMIT;
    check(
        "reservation-limit",
        e.send(json!([{"type":"note","body":{"text":"x"}}]), NOW)
            .is_err()
            && e.state.pending.is_empty(),
    );
    check(
        "encode-failure",
        e.send(
            json!([{"type":"note","at":1,"body":{"text":"x"}}]),
            MAX_SENT_AT + 1,
        )
        .is_err(),
    );
    check(
        "consumed-before-encrypt",
        e.state.reservations == 3 && e.state.pending.is_empty(),
    );
    check("https-origin", origin("http://example.com").is_err());
    check(
        "canonical-origin",
        origin("https://example.com/").is_err()
            && origin("https://EXAMPLE.com").is_err()
            && origin("https://u:p@example.com").is_err(),
    );
    let provisioned = provision("https://example.com", "127.0.0.1:8080").unwrap();
    check(
        "provision-digest",
        provisioned["relay"]["routes"][0]["send_sha256"]
            == hex(&sha256(
                &key_from_hex(provisioned["editor"]["send"]["token"].as_str().unwrap()).unwrap(),
            )),
    );
    check(
        "provision-independent",
        e.state.pairing.send.key != e.state.pairing.receive.key
            && e.state.pairing.send.token != e.peer.receive.token,
    );
    let directory = e.temp.0.to_string_lossy().into_owned();
    check(
        "removed-commands",
        ["send-tracked", "send-mirror", "retry-mirror"]
            .into_iter()
            .all(|command| {
                run(&["--state", &directory, command].map(String::from))
                    .is_err_and(|error| error.to_string() == "unknown command")
            }),
    );
}

#[test]
fn send_input_rules() {
    let (editor, app) = pairings();
    let parse = |pairing: &Pairing, value: Value| {
        send_input(&serde_json::to_vec(&value).unwrap(), pairing, NOW)
    };
    let note = json!({"type":"note","body":{"text":"x"}});
    let filled = parse(&editor, json!([note])).unwrap();
    check(
        "send-fills-id-at",
        valid_hex(filled[0]["id"].as_str().unwrap(), 32) && filled[0]["at"] == NOW,
    );
    check(
        "send-random-ids",
        parse(&editor, json!([note, note]))
            .is_ok_and(|list| list[0]["id"] != list[1]["id"] && list[0]["id"] != filled[0]["id"]),
    );
    let fixed = parse(
        &editor,
        json!([{"type":"note","id":rid(1),"at":5,"body":{"text":"x"}}]),
    )
    .unwrap();
    check(
        "send-keeps-id-at",
        fixed[0]["id"] == rid(1) && fixed[0]["at"] == 5,
    );
    check("send-empty-array", parse(&editor, json!([])).is_err());
    check(
        "send-sixty-four",
        parse(&editor, Value::Array(vec![note.clone(); 64])).is_ok_and(|list| list.len() == 64),
    );
    check(
        "send-sixty-five",
        parse(&editor, Value::Array(vec![note.clone(); 65])).is_err(),
    );
    check("send-not-array", parse(&editor, note.clone()).is_err());
    check(
        "send-unknown-member",
        parse(
            &editor,
            json!([{"type":"note","body":{"text":"x"},"extra":1}]),
        )
        .is_err(),
    );
    check(
        "send-null-id",
        parse(
            &editor,
            json!([{"type":"note","id":null,"body":{"text":"x"}}]),
        )
        .is_err(),
    );
    check(
        "send-bad-id",
        parse(
            &editor,
            json!([{"type":"note","id":"A".repeat(32),"body":{"text":"x"}}]),
        )
        .is_err(),
    );
    check(
        "send-repeat-id",
        parse(
            &editor,
            json!([{"type":"note","id":rid(1),"body":{"text":"x"}},{"type":"note","id":rid(1),"body":{"text":"y"}}]),
        )
        .is_err(),
    );
    check(
        "send-missing-body",
        parse(&editor, json!([{"type":"note"}])).is_err(),
    );
    check(
        "send-body-array",
        parse(&editor, json!([{"type":"note","body":[]}])).is_err(),
    );
    check(
        "send-session-needs-thread",
        parse(
            &editor,
            json!([{"type":"session.message","body":{"role":"user","text":"x"}}]),
        )
        .is_err(),
    );
    check(
        "send-known-body-rule",
        parse(
            &editor,
            json!([{"type":"session.message","thread":thread(1),"body":{"role":"system","text":"x"}}]),
        )
        .is_err(),
    );
    check(
        "send-strict-rule",
        parse(
            &editor,
            json!([{"type":"session.closed","thread":thread(1),"body":{"request":rid(9),"text":"done","extra":1}}]),
        )
        .is_err(),
    );
    check(
        "send-at-range",
        parse(
            &editor,
            json!([{"type":"note","at":MAX_SENT_AT + 1,"body":{"text":"x"}}]),
        )
        .is_err(),
    );
    check(
        "editor-sends-app-bound-types",
        parse(&editor, Value::Array(inputs_to_app())).is_ok_and(|list| list.len() == 5),
    );
    check(
        "app-sends-editor-bound-types",
        parse(&app, Value::Array(inputs_to_editor())).is_ok_and(|list| list.len() == 3),
    );
    check(
        "editor-refuses-editor-bound-types",
        inputs_to_editor()
            .into_iter()
            .all(|input| parse(&editor, json!([input])).is_err()),
    );
    check(
        "app-refuses-app-bound-types",
        inputs_to_app()
            .into_iter()
            .all(|input| parse(&app, json!([input])).is_err()),
    );
    check(
        "refusal-names-type",
        parse(&editor, json!([inputs_to_editor()[0]]))
            .is_err_and(|error| error.to_string() == "the editor role does not send session.send"),
    );
    let custom = json!([{"type":"org.custom","body":{"n":1}}]);
    check(
        "unknown-type-both-roles",
        parse(&editor, custom.clone()).is_ok() && parse(&app, custom).is_ok(),
    );
}

#[test]
fn send_packs_in_order() {
    let mut e = editor();
    let message = |text: &str| json!({"type":"session.message","thread":thread(1),"body":{"role":"assistant","text":text}});
    let sent = e
        .send(json!([message("a"), message("b"), message("c")]), NOW)
        .unwrap();
    let chunks = e.sent_chunks();
    check(
        "send-multi-record-chunk",
        chunks.len() == 1
            && chunks[0].total == 1
            && records(&chunks[0].data)
                .unwrap()
                .iter()
                .map(|record| record["id"].clone())
                .collect::<Vec<_>>()
                == *sent["ids"].as_array().unwrap(),
    );
    let split = e
        .send(json!([message(&"x".repeat(100_000))]), NOW + 1)
        .unwrap();
    let chunks = e.sent_chunks();
    let parts = &chunks[1..];
    check(
        "send-split-stream",
        parts.len() == 3
            && parts.iter().enumerate().all(|(index, part)| {
                part.stream == parts[0].stream && part.part == index as u64 + 1 && part.total == 3
            })
            && parts[0].stream != chunks[0].stream,
    );
    check(
        "send-split-seq",
        parts.iter().map(|part| part.seq).collect::<Vec<_>>() == [2, 3, 4]
            && e.state.reservations == 4,
    );
    check(
        "send-split-reassembles",
        records(
            &parts
                .iter()
                .map(|part| part.data.as_str())
                .collect::<String>(),
        )
        .is_ok_and(|list| list.len() == 1 && list[0]["id"] == split["ids"][0]),
    );
    check(
        "send-split-fills-parts",
        serde_json::to_string(&parts[0].data).unwrap().len() - 2 > data_budget() - 8
            && parts[2].data.len() < parts[0].data.len(),
    );
    let before = e.fake.puts.len();
    e.fake.put_limit = before;
    let first = e.send(json!([message("p1")]), NOW + 2).unwrap();
    let head = e.state.pending[0].id.clone();
    let second = e
        .send(json!([message("p2")]), NOW + 2 + QUEUE_RETRY_MS)
        .unwrap();
    check(
        "pending-queued",
        first["status"] == "queued" && first["pending"] == 1 && second["pending"] == 2,
    );
    check("pending-order", e.pending_seqs() == [5, 6]);
    check(
        "submit-head-only",
        e.fake.puts[before..]
            .iter()
            .map(|(id, _)| id.clone())
            .collect::<Vec<_>>()
            == [head.clone(), head.clone()],
    );
    let attempted = e.fake.puts.len();
    e.fake.put_limit = attempted + 1;
    let next = e.state.pending[1].id.clone();
    let third = e
        .send(json!([message("p3")]), NOW + 2 + 2 * QUEUE_RETRY_MS)
        .unwrap();
    check(
        "submit-stops-at-first-failure",
        third["status"] == "queued"
            && third["pending"] == 2
            && e.pending_seqs() == [6, 7]
            && e.fake.puts[attempted..]
                .iter()
                .map(|(id, _)| id.clone())
                .collect::<Vec<_>>()
                == [head, next],
    );
    e.fake.put_limit = usize::MAX;
    e.submit().unwrap();
    check(
        "accepted-in-seq-order",
        e.sent_chunks()
            .iter()
            .map(|chunk| chunk.seq)
            .collect::<Vec<_>>()
            == [1, 2, 3, 4, 5, 6, 7]
            && e.state.pending.is_empty(),
    );
    e.state.reservations = LIMIT - 1;
    e.save();
    check(
        "send-bound-all-or-nothing",
        e.send(json!([message(&"x".repeat(100_000))]), NOW).is_err()
            && e.state.reservations == LIMIT - 1
            && e.state.pending.is_empty(),
    );
    let mut a = app();
    check(
        "app-refuses-two-chunks",
        a.send(
            json!([{"type":"org.custom","body":{"text":"x".repeat(50_000)}}]),
            NOW,
        )
        .is_err_and(|error| error.to_string() == "the app role sends at most one chunk per call")
            && a.state.reservations == 0
            && a.fake.puts.is_empty(),
    );
    let one = a.send(Value::Array(inputs_to_editor()), NOW).unwrap();
    check(
        "app-sends-one-chunk",
        one["status"] == "sent"
            && a.sent_chunks().len() == 1
            && a.sent_chunks()[0].seq == 1
            && records(&a.sent_chunks()[0].data).unwrap().len() == 3,
    );
}

fn frame(id: &str, ack: &str, envelope: &[u8]) -> Vec<u8> {
    [
        id.as_bytes(),
        ack.as_bytes(),
        &(envelope.len() as u32).to_be_bytes(),
        envelope,
    ]
    .concat()
}

#[test]
fn parses_batch_frames() {
    let two = [
        frame(&rid(1), &rid(2), b"one"),
        frame(&rid(3), &rid(4), &[0xff; 300]),
    ]
    .concat();
    check(
        "frames-two",
        frames(&two).is_ok_and(|heads| {
            heads.len() == 2
                && heads[0].id == rid(1)
                && heads[0].ack == rid(2)
                && heads[0].envelope == b"one"
                && heads[1].id == rid(3)
                && heads[1].envelope == [0xff; 300]
        }),
    );
    check(
        "frames-empty",
        frames(&[]).is_ok_and(|heads| heads.is_empty()),
    );
    check(
        "frames-empty-envelope",
        frames(&frame(&rid(1), &rid(2), b"")).is_ok_and(|heads| heads[0].envelope.is_empty()),
    );
    check("frames-truncated-header", frames(&two[..67]).is_err());
    check("frames-truncated-body", frames(&two[..70]).is_err());
    check(
        "frames-trailing-byte",
        frames(&[two.clone(), vec![0]].concat()).is_err(),
    );
    check(
        "frames-bad-id",
        frames(&frame(&"G".repeat(32), &rid(2), b"x")).is_err(),
    );
    check(
        "frames-bad-ack",
        frames(&frame(&rid(1), &"A".repeat(32), b"x")).is_err(),
    );
    let many = |count: u32| {
        (0..count)
            .flat_map(|n| frame(&rid(n), &rid(n), b"x"))
            .collect::<Vec<u8>>()
    };
    check(
        "frames-thirty-two",
        frames(&many(32)).is_ok_and(|heads| heads.len() == 32),
    );
    check("frames-thirty-three", frames(&many(33)).is_err());
}

#[test]
fn receive_batches() {
    let mut e = editor();
    let first = e.push(1, NOW, &[send_record(1, 1, "one")]);
    let second = e.push(
        2,
        NOW,
        &[send_record(2, 1, "two"), send_record(3, 1, "three")],
    );
    e.fake.fail_ack = true;
    check("ack-failure", e.receive_fails());
    check(
        "saved-before-ack-error",
        e.state.inbox.len() == 3
            && e.fake.committed_before_ack
            && e.state.seq == 2
            && e.state.batch == [first[0].id.clone(), second[0].id.clone()],
    );
    check("ack-last-token", e.fake.acks == [second[0].ack.clone()]);
    let third = e.push(3, NOW, &[send_record(4, 1, "four")]);
    e.fake.fail_ack = false;
    let page = e.receive();
    check(
        "redelivered-uncounted",
        e.state.stale_seq == 0 && e.state.dropped == 0,
    );
    check(
        "redelivered-batch-new-chunk",
        e.state.inbox.len() == 4 && e.state.seq == 3 && e.fake.queue.is_empty(),
    );
    check(
        "receive-page-newest-first",
        page == json!([
            send_record(4, 1, "four"),
            send_record(3, 1, "three"),
            send_record(2, 1, "two"),
            send_record(1, 1, "one")
        ]),
    );
    check(
        "batch-ids-replaced",
        e.state.batch
            == [
                first[0].id.clone(),
                second[0].id.clone(),
                third[0].id.clone(),
            ],
    );
    e.push(3, NOW, &[send_record(5, 1, "replay")]);
    e.push(1, NOW, &[send_record(6, 1, "replay")]);
    e.receive();
    check(
        "stale-seq-counted",
        e.state.stale_seq == 2 && e.state.inbox.len() == 4 && e.fake.queue.is_empty(),
    );
    e.fake.queue.push_back(first[0].clone());
    e.receive();
    check(
        "stale-after-later-batch",
        e.state.stale_seq == 3 && e.state.inbox.len() == 4,
    );
    let chunk = Chunk {
        seq: 4,
        sent_at: NOW,
        stream: "a".repeat(32),
        part: 1,
        total: 1,
        data: "[]".into(),
    };
    e.fake.queue.push_back(Head {
        id: rid(70),
        ack: rid(70),
        envelope: b"invalid".to_vec(),
    });
    let mut relabelled = e.head(&chunk);
    relabelled.id = rid(71);
    relabelled.ack = rid(71);
    e.fake.queue.push_back(relabelled);
    e.fake.queue.push_back(Head {
        id: rid(72),
        ack: rid(72),
        envelope: vec![0xff, 0xfe],
    });
    e.fake.queue.push_back(Head {
        id: rid(73),
        ack: rid(73),
        envelope: encode_chunk(&[9; 32], &e.peer.context(&rid(73), true), &chunk)
            .unwrap()
            .into_bytes(),
    });
    e.push(4, NOW, &[send_record(7, 1, "after bad")]);
    e.receive();
    check("dropped-counted", e.state.dropped == 4);
    check(
        "dropped-does-not-block",
        e.state.inbox.len() == 5 && e.fake.queue.is_empty() && e.state.seq == 4,
    );
    check("dropped-not-stale", e.state.stale_seq == 3);
    e.fake.queue.push_back(Head {
        id: rid(74),
        ack: rid(74),
        envelope: b"invalid".to_vec(),
    });
    e.fake.fail_ack = true;
    let failed = e.receive_fails();
    e.fake.fail_ack = false;
    e.receive();
    check(
        "dropped-redelivered-uncounted",
        failed && e.state.dropped == 5 && e.fake.queue.is_empty(),
    );
    e.push(
        5,
        NOW,
        &[send_record(7, 1, "duplicate"), send_record(8, 1, "fresh")],
    );
    e.receive();
    check(
        "record-duplicate-id",
        e.state.inbox.len() == 6
            && e.state
                .inbox
                .iter()
                .filter(|record| record["id"] == rid(7))
                .map(|record| record["body"]["text"].clone())
                .collect::<Vec<_>>()
                == ["after bad"],
    );
    e.push_chunk(&Chunk {
        seq: 6,
        data: "{}".into(),
        ..chunk.clone()
    });
    e.receive();
    check(
        "data-not-array-dropped",
        e.state.dropped == 6 && e.state.seq == 6 && e.state.inbox.len() == 6,
    );
    let unknown = json!({"type":"future.kind","id":rid(20),"at":NOW,"body":{"x":1},"later":[1]});
    let malformed_answer = json!({"type":"session.answer","id":rid(21),"thread":thread(1),"at":NOW,"body":{"request":rid(9),"index":1,"extra":1}});
    e.push_chunk(&Chunk {
        seq: 7,
        data: json!([{"type":"note"}, unknown, malformed_answer, send_record(22, 1, "kept")])
            .to_string(),
        ..chunk.clone()
    });
    e.receive();
    check(
        "receive-keeps-unknown-record",
        e.state.inbox.contains(&unknown),
    );
    check(
        "receive-drops-malformed-records",
        e.state.inbox.len() == 8 && !e.inbox_ids().contains(&rid(21)),
    );
    check(
        "unknown-record-no-delivery",
        !e.state.deliveries.contains_key(&rid(20)),
    );
    check(
        "delivery-sent-at",
        e.state.deliveries.get(&rid(22))
            == Some(&Delivery {
                sent_at: NOW,
                state: DeliveryState::New,
            }),
    );
}

#[test]
fn receive_reads_eight_batches() {
    let mut e = editor();
    let count = (MAX_BATCHES * MAX_BATCH + 5) as u32;
    for n in 0..count {
        e.push(u64::from(n) + 1, NOW, &[send_record(n, 1, "x")]);
    }
    let page = e.receive();
    check(
        "receive-batch-bound",
        e.state.inbox.len() == 256 && e.fake.queue.len() == 5 && e.fake.acks.len() == 8,
    );
    check("receive-batch-size", e.state.batch.len() == 32);
    check(
        "receive-page-size",
        page.as_array().unwrap().len() == 16
            && page[0]["id"] == rid(255)
            && page[15]["id"] == rid(240),
    );
    e.receive();
    check(
        "receive-rest",
        e.state.inbox.len() == 261 && e.fake.queue.is_empty(),
    );
    check(
        "inbox-first-page",
        inbox_page(&e.state, 0).unwrap()[0]["id"] == rid(260),
    );
    check(
        "inbox-older-page",
        ids(&json!({"page": inbox_page(&e.state, 256).unwrap()}), "page")
            == (0..5).rev().map(rid).collect::<Vec<_>>(),
    );
    check(
        "inbox-past-end",
        inbox_page(&e.state, 261).unwrap() == json!([]),
    );
}

#[test]
fn receive_streams() {
    let mut e = editor();
    let parts = |record: &Value| pack(std::slice::from_ref(record)).unwrap().remove(0);
    let part = |data: &[String], index: usize, seq: u64, stream: &str, total: u64| Chunk {
        seq,
        sent_at: NOW + seq,
        stream: stream.repeat(32),
        part: index as u64 + 1,
        total,
        data: data[index].clone(),
    };
    let one = parts(&large(1));
    check("stream-three-parts", one.len() == 3);
    e.push_chunk(&part(&one, 0, 1, "a", 3));
    e.push_chunk(&part(&one, 1, 2, "a", 3));
    e.receive();
    check(
        "partial-saved",
        e.state.inbox.is_empty()
            && e.state.seq == 2
            && e.fake.committed_before_ack
            && state_file(&e.store)["partial"]
                == json!({"stream":"a".repeat(32),"total":3,"parts":[one[0], one[1]]}),
    );
    e.push_chunk(&part(&one, 2, 3, "a", 3));
    e.receive();
    check(
        "stream-reassembled",
        e.state.inbox == vec![large(1)] && e.state.partial.is_none(),
    );
    let two = parts(&large(2));
    e.push_chunk(&part(&two, 0, 4, "b", 3));
    e.push_chunk(&part(&two, 1, 5, "b", 3));
    e.push(6, NOW, &[send_record(3, 1, "single")]);
    e.push_chunk(&part(&two, 2, 7, "b", 3));
    e.receive();
    check(
        "partial-discarded-by-other-stream",
        e.inbox_ids() == [rid(1), rid(3)] && e.state.partial.is_none(),
    );
    check(
        "discarded-stream-uncounted",
        e.state.dropped == 0 && e.state.stale_seq == 0 && e.state.seq == 7,
    );
    let four = parts(&large(4));
    e.push_chunk(&part(&four, 1, 8, "c", 3));
    e.receive();
    check(
        "partial-out-of-order",
        e.state.partial.is_none() && e.state.inbox.len() == 2 && e.state.seq == 8,
    );
    let five = parts(&large(5));
    e.push_chunk(&part(&four, 0, 9, "c", 3));
    e.push_chunk(&part(&five, 0, 10, "d", 3));
    e.push_chunk(&part(&five, 1, 11, "d", 3));
    e.push_chunk(&part(&five, 2, 12, "d", 3));
    e.receive();
    check(
        "partial-restart",
        e.inbox_ids() == [rid(1), rid(3), rid(5)] && e.state.partial.is_none(),
    );
    let six = parts(&large(6));
    e.push_chunk(&part(&six, 0, 13, "e", 3));
    e.push_chunk(&part(&six, 1, 14, "e", 4));
    e.push_chunk(&part(&six, 2, 15, "e", 3));
    e.receive();
    check(
        "stream-total-mismatch",
        e.state.inbox.len() == 3 && e.state.partial.is_none() && e.state.seq == 15,
    );
    let threaded = json!({"type":"org.large","id":rid(7),"at":NOW,"body":{"text":"x".repeat(100_000)},"thread":thread(1)});
    let seven = parts(&threaded);
    e.push_chunk(&part(&seven, 0, 16, "f", 3));
    e.push_chunk(&part(&seven, 1, 17, "f", 3));
    e.push_chunk(&part(&seven, 2, 18, "f", 3));
    e.receive();
    check(
        "stream-single-batch",
        e.state.inbox.last() == Some(&threaded) && e.state.inbox.len() == 4,
    );
}

#[test]
fn app_role_receives() {
    let mut a = app();
    let info = json!({"type":"session.info","id":rid(1),"thread":thread(1),"at":NOW,"body":{"title":"Fix it"}});
    a.push(3, NOW, &[info.clone(), send_record(2, 1, "wrong way")]);
    let id = rid(60);
    let section = Section {
        name: "sessions".into(),
        sent_at: NOW,
        body: object(json!({"items":[],"cut":0})),
    };
    a.fake.queue.push_back(Head {
        envelope: encode_section(
            &key_from_hex(&a.peer.send.key).unwrap(),
            &a.peer.context(&id, true),
            &section,
        )
        .unwrap()
        .into_bytes(),
        ack: id.clone(),
        id,
    });
    a.receive();
    check(
        "app-stores-seq",
        a.state.seq == 3 && a.state.batch.len() == 2 && a.store.load().is_ok(),
    );
    check(
        "app-stores-records",
        a.state.inbox == vec![info, send_record(2, 1, "wrong way")],
    );
    check("app-no-deliveries", a.state.deliveries.is_empty());
    check("section-in-queue-dropped", a.state.dropped == 1);
    a.push(3, NOW, &[send_record(4, 1, "replay")]);
    a.receive();
    check(
        "app-counts-stale",
        a.state.stale_seq == 1 && a.store.load().is_ok_and(|state| state.stale_seq == 1),
    );
    check(
        "app-sync-refused",
        a.sync_with(registration(&instance(1), vec![]), NOW, &no_stat)
            .is_err_and(|error| error.to_string() == "sync requires the editor role"),
    );
}

#[test]
fn migrates_v5_editor_state() {
    let mut e = editor();
    let pairing = serde_json::to_value(&e.state.pairing).unwrap();
    let v5 = json!({
        "pairing": pairing,
        "reservations": 7,
        "pending": [{"id":rid(90),"envelope":"old.envelope","mirror":true}],
        "inbox": [
            {"id":rid(1),"text":"plain reply","reply_to":rid(50)},
            {"id":rid(2),"text":"no reply"},
            {"id":rid(3),"text":"new chat","thread_id":thread(1)},
            {"id":rid(4),"text":"delivered chat","thread_id":thread(1),"reply_to":rid(51)},
            {"id":rid(5),"text":"STRAPS-ANSWER/1 {\"choice\":1}","thread_id":thread(1),"reply_to":rid(52)},
            {"id":rid(6),"text":"reported","thread_id":thread(2)},
        ],
        "app_seq": 5,
        "deliveries": {
            (rid(3)): {"sent_at":NOW,"state":"new"},
            (rid(4)): {"sent_at":NOW - 1,"state":"delivered"},
            (rid(5)): {"sent_at":NOW,"state":"new"},
            (rid(6)): {"sent_at":NOW - 2,"state":"reported"},
        },
        "instances": [{"id":instance(1),"pid":1,"sessions":[{"thread_id":thread(1),"title":"t"}],"mirror":true}],
        "stale_seq": 2,
        "stale_seq_last": rid(70),
        "pruned_new": 1,
        "roster_digest": "0".repeat(64),
        "roster_sent_ms": NOW,
        "roster_unsupported_ms": 1,
        "roster_failures": 2,
        "roster_retry_ms": 3,
    });
    write_state(&e.store, &v5);
    e.reload();
    let file = state_file(&e.store);
    check("migrate-version", file["version"] == 6);
    check(
        "migrate-pairing-reservations",
        file["pairing"] == pairing && file["reservations"] == 7,
    );
    check("migrate-pending-dropped", file["pending"] == json!([]));
    check(
        "migrate-roster-dropped",
        file.as_object().unwrap().keys().all(|key| {
            !key.starts_with("roster_")
                && !matches!(key.as_str(), "instances" | "app_seq" | "stale_seq_last")
        }),
    );
    check(
        "migrate-note-reply",
        e.state.inbox[0]
            == json!({"type":"note.reply","id":rid(1),"at":0,"body":{"text":"plain reply","reply":rid(50)}}),
    );
    check(
        "migrate-session-send",
        e.state.inbox[1]
            == json!({"type":"session.send","id":rid(3),"thread":thread(1),"at":NOW,"body":{"text":"new chat"}}),
    );
    check(
        "migrate-reply-member",
        e.state.inbox[2]
            == json!({"type":"session.send","id":rid(4),"thread":thread(1),"at":NOW - 1,"body":{"text":"delivered chat","reply":rid(51)}}),
    );
    check(
        "migrate-rest-dropped",
        e.inbox_ids() == [rid(1), rid(3), rid(4), rid(6)],
    );
    check(
        "migrate-deliveries-kept",
        e.state.deliveries.len() == 3
            && e.state.deliveries[&rid(3)]
                == Delivery {
                    sent_at: NOW,
                    state: DeliveryState::New,
                }
            && e.delivery_state(&rid(4)) == Some(DeliveryState::Delivered)
            && e.delivery_state(&rid(6)) == Some(DeliveryState::Reported),
    );
    check(
        "migrate-counters",
        e.state.seq == 5 && e.state.stale_seq == 2 && e.state.pruned_new == 1,
    );
    let migrated = fs::read(e.store.dir.join("state.json")).unwrap();
    e.reload();
    check(
        "migrate-in-place-once",
        fs::read(e.store.dir.join("state.json")).unwrap() == migrated,
    );
    check(
        "migrate-reply-command",
        e.reply(&rid(50)) == e.state.inbox[0] && e.reply(&rid(51)).is_null(),
    );
    let report = e.sync(&instance(1), &[thread(1)], NOW);
    check(
        "migrate-new-delivered",
        ids(&report, "deliver") == [rid(3)]
            && report["undeliverable"] == json!([])
            && report["stale_seq"] == 2
            && report["pruned_new"] == 1,
    );
    let sent = e
        .send(json!([{"type":"note","body":{"text":"x"}}]), NOW)
        .unwrap();
    check(
        "migrate-editor-send",
        sent["status"] == "sent" && e.sent_chunks()[0].seq == 10,
    );
}

#[test]
fn migrates_v5_app_state() {
    let mut a = app();
    let pairing = serde_json::to_value(&a.state.pairing).unwrap();
    let v5 = json!({
        "pairing": pairing,
        "reservations": 3,
        "pending": [{"id":rid(90),"envelope":"old.envelope"}],
        "inbox": [
            {"id":rid(1),"text":"plain"},
            {"id":rid(2),"text":"titled","from":"Session"},
            {"id":rid(3),"text":"threaded","from":"Session","thread_id":thread(1)},
            {"id":rid(4),"text":"reply","reply_to":rid(50)},
        ],
    });
    write_state(&a.store, &v5);
    check("migrate-app-loads", a.store.load().is_ok());
    a.reload();
    let file = state_file(&a.store);
    check(
        "migrate-app-members",
        file["version"] == 6
            && file["pairing"] == pairing
            && file["reservations"] == 3
            && file["pending"] == json!([]),
    );
    check(
        "migrate-app-inbox",
        a.state.inbox
            == vec![
                json!({"type":"note.reply","id":rid(4),"at":0,"body":{"text":"reply","reply":rid(50)}}),
            ],
    );
    check("migrate-app-no-deliveries", a.state.deliveries.is_empty());
    let sent = a.send(Value::Array(inputs_to_editor()), NOW).unwrap();
    check(
        "migrate-app-send",
        sent["status"] == "sent" && a.sent_chunks()[0].seq == 4,
    );
    let mut versioned = state_file(&a.store);
    versioned["version"] = json!(7);
    write_state(&a.store, &versioned);
    check(
        "load-version-other",
        a.store
            .load()
            .is_err_and(|error| error.to_string() == "state version 7 is not supported"),
    );
    versioned["version"] = json!(null);
    write_state(&a.store, &versioned);
    check("load-version-null", a.store.load().is_err());
    write_state(&a.store, &json!({"pairing": pairing}));
    check("load-incomplete-v5", a.store.load().is_err());
}

#[test]
fn load_checks_state() {
    let mut e = editor();
    e.sync(&instance(1), &[thread(1)], NOW);
    e.push(
        1,
        NOW,
        &[
            send_record(1, 1, "one"),
            json!({"type":"future.kind","id":rid(2),"at":NOW,"body":{}}),
        ],
    );
    e.receive();
    let saved = state_file(&e.store);
    let loads = |value: &Value| {
        write_state(&e.store, value);
        e.store.load().is_ok()
    };
    let with = |path: &[&str], value: Value| {
        let mut changed = saved.clone();
        let (last, parents) = path.split_last().unwrap();
        let mut target = &mut changed;
        for name in parents {
            target = match name.parse::<usize>() {
                Ok(index) if name.len() == 1 => &mut target[index],
                _ => &mut target[*name],
            };
        }
        target[*last] = value;
        changed
    };
    let slot = saved["slots"]["sessions"].clone();
    let stored_session = saved["instances"][0]["sessions"][0].clone();
    let delivery = json!({"sent_at":NOW,"state":"new"});
    check("load-bounds-accepted", loads(&saved));
    check("load-unknown-member", !loads(&with(&["extra"], json!(1))));
    check(
        "load-orphan-delivery",
        !loads(&with(&["deliveries", &rid(99)], delivery.clone())),
    );
    check(
        "load-delivery-other-type",
        !loads(&with(&["deliveries", &rid(2)], delivery.clone())),
    );
    check(
        "load-delivery-sent-at",
        !loads(&with(
            &["deliveries", &rid(1), "sent_at"],
            json!(MAX_SENT_AT + 1),
        )),
    );
    check(
        "load-seq-bound",
        !loads(&with(&["seq"], json!(MAX_SEQ + 1))),
    );
    check("load-seq-max", loads(&with(&["seq"], json!(MAX_SEQ))));
    check(
        "load-reservations-bound",
        !loads(&with(&["reservations"], json!(LIMIT + 1))),
    );
    check(
        "load-batch-bound",
        !loads(&with(&["batch"], json!(vec![rid(1); 33]))),
    );
    check("load-batch-format", !loads(&with(&["batch"], json!(["x"]))));
    let partial =
        |total: u64, parts: Value| json!({"stream":"a".repeat(32),"total":total,"parts":parts});
    check(
        "load-partial-accepted",
        loads(&with(&["partial"], partial(3, json!(["a", "b"])))),
    );
    check(
        "load-partial-total",
        !loads(&with(&["partial"], partial(1, json!(["a"])))),
    );
    check(
        "load-partial-total-above",
        !loads(&with(&["partial"], partial(17, json!(["a"])))),
    );
    check(
        "load-partial-empty",
        !loads(&with(&["partial"], partial(3, json!([])))),
    );
    check(
        "load-partial-complete",
        !loads(&with(&["partial"], partial(2, json!(["a", "b"])))),
    );
    check(
        "load-partial-stream",
        !loads(&with(&["partial", "stream"], json!("A".repeat(32)))),
    );
    check(
        "load-null-partial",
        !loads(&with(&["partial"], json!(null))),
    );
    check(
        "load-slot-number",
        !loads(&with(&["slots", "sessions", "n"], json!(16))),
    );
    check(
        "load-slot-duplicate-number",
        !loads(&with(&["slots", "machine", "n"], json!(0))),
    );
    check(
        "load-slot-id",
        !loads(&with(&["slots", "sessions", "id"], json!("x"))),
    );
    check(
        "load-slot-digest",
        !loads(&with(&["slots", "sessions", "digest"], json!("x"))),
    );
    check(
        "load-slot-name",
        !loads(&with(
            &["slots", "Bad Name"],
            json!({"n":5,"digest":slot["digest"],"id":slot["id"],"envelope":"e","encrypted_ms":1,"written_ms":1}),
        )),
    );
    check(
        "load-instance-bound",
        !loads(&with(
            &["instances"],
            Value::Array(
                (0..17)
                    .map(|n| json!({"id":instance(n),"pid":1,"sessions":[]}))
                    .collect(),
            ),
        )),
    );
    check(
        "load-instance-bad-id",
        !loads(&with(&["instances", "0", "id"], json!("x"))),
    );
    check(
        "load-instance-pid-zero",
        !loads(&with(&["instances", "0", "pid"], json!(0))),
    );
    check(
        "load-instance-duplicate",
        !loads(&with(
            &["instances"],
            json!([saved["instances"][0], saved["instances"][0]]),
        )),
    );
    let many = |count: u32| {
        Value::Array(
            (0..count)
                .map(|n| {
                    let mut entry = stored_session.clone();
                    entry["thread"] = thread(n).into();
                    entry
                })
                .collect(),
        )
    };
    check(
        "load-session-bound",
        !loads(&with(&["instances", "0", "sessions"], many(65))),
    );
    let mut mirror = with(&["instances", "0", "sessions"], many(65));
    mirror["instances"][0]["mirror"] = json!(true);
    check("load-mirror-sessions", loads(&mirror));
    check(
        "load-session-status",
        !loads(&with(
            &["instances", "0", "sessions", "0", "status"],
            json!("busy"),
        )),
    );
    check(
        "load-session-title",
        !loads(&with(
            &["instances", "0", "sessions", "0", "title"],
            json!("a\nb"),
        )),
    );
    check(
        "load-session-thread",
        !loads(&with(
            &["instances", "0", "sessions", "0", "thread"],
            json!("x"),
        )),
    );
    check(
        "load-session-repeat-thread",
        !loads(&with(
            &["instances", "0", "sessions"],
            json!([stored_session, stored_session]),
        )),
    );
    check(
        "load-session-parent-self",
        !loads(&with(
            &["instances", "0", "sessions", "0", "parent"],
            json!(thread(1)),
        )),
    );
    check(
        "load-session-open",
        !loads(&with(
            &["instances", "0", "sessions", "0", "open"],
            json!(vec![rid(1); 17]),
        )),
    );
    check(
        "load-instance-cwd",
        !loads(&with(&["instances", "0", "cwd"], json!("a".repeat(257)))),
    );
    check(
        "load-instance-section-name",
        !loads(&with(&["instances", "0", "sections"], json!({"Bad":{}}))),
    );
    check(
        "load-null-start",
        !loads(&with(&["instances", "0", "start"], json!(null))),
    );
}

#[test]
fn sync_writes_sections() {
    let mut e = editor();
    let at = |e: &mut Side, status: &str, now: u64| {
        let input = json!({"instance":instance(1),"pid":own_pid(),"cwd":"/work","sessions":[{"thread":thread(1),"title":"Fix it","parent":thread(2),"status":status,"as_of":NOW - 5,"open":[rid(9)]}]});
        e.sync_with(input, now, &no_stat).unwrap()
    };
    let first = at(&mut e, "working", NOW);
    check(
        "sections-first-write",
        first["slots"] == "sent"
            && e.fake.slot_puts.iter().map(|put| put.0).collect::<Vec<_>>() == [0, 1],
    );
    check(
        "sessions-section-shape",
        e.section("sessions")
            == Section {
                name: "sessions".into(),
                sent_at: NOW,
                body: object(
                    json!({"items":[{"thread":thread(1),"title":"Fix it","parent":thread(2),"status":"working","as_of":NOW - 5,"open":[rid(9)]}],"cut":0}),
                ),
            },
    );
    check(
        "machine-section-shape",
        e.section("machine")
            == Section {
                name: "machine".into(),
                sent_at: NOW,
                body: object(
                    json!({"host":"testhost","instances":[{"id":instance(1),"cwd":"/work","sessions":1}],"system":{"cores":1},"live":true}),
                ),
            },
    );
    check(
        "slot-reserved-before-put",
        e.fake.reserved_at_slot_put == [1, 2] && e.fake.saved_before_put,
    );
    check(
        "sync-output-members",
        first
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect::<Vec<_>>()
            == [
                "status",
                "slots",
                "cut",
                "pending",
                "deliver",
                "undeliverable",
                "stale_seq",
                "pruned_new",
                "dropped",
                "reservations_left",
                "section_errors",
                "sections_checked",
                "more",
            ],
    );
    check("reservations-left", first["reservations_left"] == LIMIT - 2);
    let bytes = fs::read(e.store.dir.join("state.json")).unwrap();
    let same = at(&mut e, "working", NOW + 1000);
    check(
        "sections-unchanged",
        same["slots"] == "unchanged"
            && same.get("held_ms").is_none()
            && e.fake.slot_puts.len() == 2,
    );
    check(
        "sync-no-change-no-write",
        fs::read(e.store.dir.join("state.json")).unwrap() == bytes,
    );
    let held = at(&mut e, "blocked", NOW + 2000);
    check(
        "section-held",
        held["slots"] == "unchanged"
            && held["held_ms"] == 3000
            && e.fake.slot_puts.len() == 2
            && e.state.reservations == 2,
    );
    let last = at(&mut e, "blocked", NOW + HOLD_MS - 1);
    check(
        "hold-last-millisecond",
        last["held_ms"] == 1 && e.fake.slot_puts.len() == 2,
    );
    let written = at(&mut e, "blocked", NOW + HOLD_MS);
    check(
        "hold-ends",
        written["slots"] == "sent"
            && written.get("held_ms").is_none()
            && e.fake.slot_puts.len() == 3
            && e.fake.slot_puts[2].0 == 0
            && e.state.reservations == 3,
    );
    check(
        "changed-section-content",
        e.section("sessions").sent_at == NOW + HOLD_MS && e.items()[0]["status"] == "blocked",
    );
    check(
        "write-new-identifier",
        e.fake.slot_puts[2].1 != e.fake.slot_puts[0].1
            && e.fake.slot_puts[2].2 != e.fake.slot_puts[0].2,
    );
    let early = at(&mut e, "blocked", NOW + MACHINE_TOUCH_MS - 1);
    check(
        "touch-machine-not-due",
        early["slots"] == "unchanged" && e.fake.slot_puts.len() == 3,
    );
    let touched = at(&mut e, "blocked", NOW + MACHINE_TOUCH_MS);
    check(
        "touch-machine",
        touched["slots"] == "sent"
            && e.fake.slot_puts.len() == 4
            && e.fake.slot_puts[3] == e.fake.slot_puts[1],
    );
    check(
        "touch-no-reservation",
        e.state.reservations == 3 && e.fake.reserved_at_slot_put[3] == 3,
    );
    let due = NOW + HOLD_MS + TOUCH_MS;
    at(&mut e, "blocked", due - 1);
    check(
        "touch-sessions-not-due",
        e.fake.slot_puts.len() == 5 && e.fake.slot_puts[4] == e.fake.slot_puts[1],
    );
    at(&mut e, "blocked", due);
    check(
        "touch-sessions",
        e.fake.slot_puts.len() == 6
            && e.fake.slot_puts[5] == e.fake.slot_puts[2]
            && e.state.reservations == 3,
    );
    at(&mut e, "blocked", NOW);
    check(
        "touch-clock-backwards",
        e.fake.slot_puts.len() == 8 && e.state.reservations == 3,
    );
}

#[test]
fn sync_publishes_extension_sections() {
    let mut e = editor();
    let input = |n: u32, sections: Value| json!({"instance":instance(n),"pid":own_pid(),"sessions":[],"sections":sections});
    e.sync_with(input(1, json!({"org":{"b":2,"a":1}})), NOW, &no_stat)
        .unwrap();
    check(
        "extension-single",
        e.section("org").body
            == object(json!({"instances":[{"id":instance(1),"body":{"a":1,"b":2}}]})),
    );
    e.sync_with(
        input(2, json!({"org":{"n":2},"zeta.x":{}})),
        NOW + HOLD_MS,
        &no_stat,
    )
    .unwrap();
    check(
        "extension-section-shape",
        e.section("org")
            == Section {
                name: "org".into(),
                sent_at: NOW + HOLD_MS,
                body: object(
                    json!({"instances":[{"id":instance(1),"body":{"a":1,"b":2}},{"id":instance(2),"body":{"n":2}}]}),
                ),
            },
    );
    check(
        "extension-slot-numbers",
        ["sessions", "machine", "org", "zeta.x"].map(|name| e.state.slots[name].n) == [0, 1, 2, 3],
    );
    let puts = e.fake.slot_puts.len();
    let again = e
        .sync_with(
            input(1, json!({"org":{"a":1,"b":2}})),
            NOW + 2 * HOLD_MS,
            &no_stat,
        )
        .unwrap();
    check(
        "canonical-key-order",
        again["slots"] == "unchanged" && e.fake.slot_puts.len() == puts,
    );
    check(
        "section-name-reserved",
        e.refused(input(1, json!({"sessions":{}}))) && e.refused(input(1, json!({"machine":{}}))),
    );
    check(
        "section-name-invalid",
        e.refused(input(1, json!({"Bad":{}}))),
    );
    check(
        "sections-not-object",
        e.refused(input(1, json!([{"x":{}}]))),
    );
    check(
        "sections-count",
        e.refused(input(
            1,
            Value::Object((0..17).map(|n| (format!("n{n:02}"), json!({}))).collect()),
        )),
    );
    let limit = e.sync_with(
        input(1, json!({"org":{"a":1,"b":2},"big":{"t":"a".repeat(2040)}})),
        NOW + 10_000,
        &no_stat,
    );
    check(
        "section-body-at-limit",
        limit.is_ok_and(|report| report["slots"] == "sent") && e.state.slots["big"].n == 4,
    );
    let before = e.state.reservations;
    let names: Object = (0..12)
        .map(|n| (format!("m{n:02}"), json!({"v":n})))
        .collect();
    let full = e
        .sync_with(input(3, Value::Object(names)), NOW + 20_000, &no_stat)
        .unwrap();
    check(
        "seventeenth-name-error",
        full["section_errors"]
            == json!([{"name":"m11","error":"all 16 slots hold other sections"}])
            && full["slots"] == "sent"
            && e.state.slots.len() == 16
            && !e.state.slots.contains_key("m11"),
    );
    check(
        "seventeenth-no-reservation",
        e.state.reservations == before + 12,
    );
    let empty = e
        .sync_with(input(3, json!([])), NOW + 30_000, &no_stat)
        .unwrap();
    check(
        "sections-empty-array",
        empty["section_errors"] == json!([]) && e.state.instances[2].sections.is_empty(),
    );
    let mark = e.fake.slot_puts.len();
    let written = NOW + 20_000;
    e.sync_with(input(3, json!([])), written + SLOT_EXPIRY_MS - 1, &no_stat)
        .unwrap();
    check("slot-map-kept", e.state.slots.len() == 16);
    check(
        "unsupplied-not-touched",
        e.fake.slot_puts.len() == mark + 5 && e.fake.slot_puts[mark..].iter().all(|put| put.0 < 5),
    );
    let fresh = e
        .sync_with(
            input(3, json!({"fresh":{}})),
            written + SLOT_EXPIRY_MS,
            &no_stat,
        )
        .unwrap();
    check(
        "slot-map-expired",
        e.state.slots.len() == 6 && !e.state.slots.contains_key("m00"),
    );
    check(
        "slot-number-reused",
        e.state.slots["fresh"].n == 5 && fresh["section_errors"] == json!([]),
    );
}

#[test]
fn sync_leaves_out_refused_sections() {
    let mut e = editor();
    let input = |sections: Value| json!({"instance":instance(1),"pid":own_pid(),"sessions":[{"thread":thread(1),"title":"title","status":"idle","as_of":NOW}],"sections":sections});
    let floats = Value::Array(vec![json!(1e-05); 340]);
    let mixed = e
        .sync_with(
            input(json!({
                "good":{"n":1},
                "holes":[null,1],
                "wide":{"t":"a".repeat(2041)},
                "floats":{"v":floats},
                "text":"x",
            })),
            NOW,
            &no_stat,
        )
        .unwrap();
    check(
        "refused-section-sync-ok",
        mixed["status"] == "ok" && mixed["slots"] == "sent" && e.items().len() == 1,
    );
    check(
        "refused-section-not-object-named",
        mixed["section_errors"]
            .as_array()
            .unwrap()
            .contains(&json!({"name":"holes","error":"body is not an object"}))
            && mixed["section_errors"]
                .as_array()
                .unwrap()
                .contains(&json!({"name":"text","error":"body is not an object"})),
    );
    check(
        "refused-section-too-large-named",
        mixed["section_errors"]
            .as_array()
            .unwrap()
            .contains(&json!({"name":"wide","error":"body exceeds 2048 bytes"})),
    );
    check(
        "refused-section-serde-size-named",
        mixed["section_errors"]
            .as_array()
            .unwrap()
            .contains(&json!({"name":"floats","error":"body exceeds 2048 bytes"})),
    );
    check(
        "refused-section-count",
        mixed["section_errors"].as_array().unwrap().len() == 4,
    );
    check(
        "refused-section-left-out",
        e.state.instances[0].sections.keys().collect::<Vec<_>>() == ["good"]
            && e.state.slots.keys().collect::<Vec<_>>() == ["good", "machine", "sessions"],
    );
    check(
        "refused-section-good-published",
        e.section("good").body == object(json!({"instances":[{"id":instance(1),"body":{"n":1}}]})),
    );
    let replaced = e
        .sync_with(input(json!({"good":[1]})), NOW + HOLD_MS, &no_stat)
        .unwrap();
    check(
        "refused-section-replaces-stored-body",
        replaced["section_errors"] == json!([{"name":"good","error":"body is not an object"}])
            && e.state.instances[0].sections.is_empty(),
    );
    let mut full = editor();
    let names: Object = (0..14)
        .map(|n| (format!("m{n:02}"), json!({"v":n})))
        .collect();
    full.sync_with(
        json!({"instance":instance(2),"pid":own_pid(),"sessions":[],"sections":names}),
        NOW,
        &no_stat,
    )
    .unwrap();
    let both = full
        .sync_with(
            json!({"instance":instance(3),"pid":own_pid(),"sessions":[],"sections":{"a-bad":[],"z-late":{}}}),
            NOW + HOLD_MS,
            &no_stat,
        )
        .unwrap();
    check(
        "refused-section-with-slot-error",
        both["section_errors"]
            == json!([
                {"name":"a-bad","error":"body is not an object"},
                {"name":"z-late","error":"all 16 slots hold other sections"},
            ]),
    );
    let leaving = e
        .sync_with(
            json!({"instance":instance(1),"pid":own_pid(),"sessions":[],"leave":true,"sections":{"x":[]}}),
            NOW + 2 * HOLD_MS,
            &no_stat,
        )
        .unwrap();
    check(
        "refused-section-leave-output",
        leaving.get("section_errors").is_none() && leaving["status"] == "ok",
    );
}

#[test]
fn sync_backs_off_slot_writes() {
    let mut e = editor();
    let one = [thread(1)];
    let two = [thread(1), thread(2)];
    e.fake.slot_status.push_back(Ok(503));
    let failed = e.sync(&instance(1), &one, NOW);
    check(
        "slot-failed",
        failed["slots"] == "failed"
            && failed["slots_error"] == "relay slot write returned 503"
            && e.fake.slot_puts.len() == 1
            && failed["deliver"] == json!([]),
    );
    check(
        "slot-failed-state",
        e.state.slots_failures == 1
            && e.state.slots_retry_ms == NOW + SLOT_RETRY_FIRST_MS
            && e.state.reservations == 1
            && e.state.slots["sessions"].written_ms == 0
            && !e.state.slots.contains_key("machine"),
    );
    let retrying = e.sync(&instance(1), &one, NOW + SLOT_RETRY_FIRST_MS - 1);
    check(
        "slot-retrying",
        retrying["slots"] == "retrying"
            && retrying.get("slots_error").is_none()
            && e.fake.slot_puts.len() == 1
            && e.state.reservations == 1,
    );
    e.fake.slot_status.push_back(Err("down".into()));
    let second = e.sync(&instance(1), &one, NOW + SLOT_RETRY_FIRST_MS);
    check(
        "retry-saved-envelope",
        e.fake.slot_puts.len() == 2
            && e.fake.slot_puts[1] == e.fake.slot_puts[0]
            && e.state.reservations == 1,
    );
    check(
        "slot-transport-error",
        second["slots"] == "failed" && second["slots_error"] == "relay slot write failed: down",
    );
    check(
        "slot-backoff-doubles",
        e.state.slots_failures == 2 && e.state.slots_retry_ms == NOW + 3 * SLOT_RETRY_FIRST_MS,
    );
    let changed = e.sync(&instance(1), &two, NOW + SLOT_RETRY_FIRST_MS + 1);
    check(
        "backoff-before-reservation",
        changed["slots"] == "retrying" && e.state.reservations == 1 && e.fake.slot_puts.len() == 2,
    );
    e.state.slots_failures = 40;
    e.state.slots_retry_ms = 0;
    e.save();
    e.fake.slot_status.push_back(Ok(500));
    let cap = NOW + HOUR;
    e.sync(&instance(1), &two, cap);
    check(
        "slot-backoff-cap",
        e.state.slots_failures == 41
            && e.state.slots_retry_ms == cap + SLOT_RETRY_MAX_MS
            && e.state.reservations == 2
            && e.fake.slot_puts.len() == 3,
    );
    let waits = e.sync(&instance(1), &two, cap + 1);
    check(
        "slot-retry-at-cap-waits",
        waits["slots"] == "retrying" && e.fake.slot_puts.len() == 3,
    );
    e.state.slots_retry_ms = cap + SLOT_RETRY_MAX_MS + 2;
    e.save();
    let recovered = e.sync(&instance(1), &two, cap + 1);
    check(
        "slot-retry-ahead-expired",
        recovered["slots"] == "sent"
            && e.fake.slot_puts.len() == 5
            && e.fake.slot_puts[3] == e.fake.slot_puts[2],
    );
    check(
        "slot-recovers",
        e.state.slots_failures == 0
            && e.state.slots_retry_ms == 0
            && e.state.reservations == 3
            && e.state.slots["sessions"].written_ms == cap + 1
            && e.state.slots["machine"].written_ms == cap + 1,
    );

    let mut e = editor();
    e.fake.slot_status.push_back(Ok(404));
    let unsupported = e.sync(&instance(1), &one, NOW);
    check(
        "slot-unsupported",
        unsupported["slots"] == "unsupported"
            && unsupported.get("slots_error").is_none()
            && e.fake.slot_puts.len() == 1
            && e.state.slots_unsupported_ms == NOW
            && e.state.slots_failures == 0,
    );
    let skipped = e.sync(&instance(1), &two, NOW + UNSUPPORTED_MS - 1);
    check(
        "slot-unsupported-skip",
        skipped["slots"] == "unsupported"
            && e.fake.slot_puts.len() == 1
            && e.state.reservations == 1,
    );
    e.fake.slot_status.push_back(Ok(405));
    let again = e.sync(&instance(1), &one, NOW + UNSUPPORTED_MS);
    check(
        "slot-unsupported-expires",
        again["slots"] == "unsupported"
            && e.fake.slot_puts.len() == 2
            && e.fake.slot_puts[1] == e.fake.slot_puts[0]
            && e.state.slots_unsupported_ms == NOW + UNSUPPORTED_MS
            && e.state.reservations == 1,
    );
    let supported = e.sync(&instance(1), &one, NOW + 2 * UNSUPPORTED_MS);
    check(
        "slot-unsupported-recovers",
        supported["slots"] == "sent"
            && e.state.slots_unsupported_ms == 0
            && e.fake.slot_puts.len() == 4,
    );
    e.state.slots_unsupported_ms = NOW + 3 * UNSUPPORTED_MS;
    e.save();
    let ahead = e.sync(&instance(1), &two, NOW + 2 * UNSUPPORTED_MS + HOLD_MS);
    check(
        "slot-unsupported-ahead-expired",
        ahead["slots"] == "sent" && e.fake.slot_puts.len() == 6,
    );

    let mut e = editor();
    e.push(1, NOW, &[send_record(1, 1, "one")]);
    e.receive();
    e.state.reservations = LIMIT;
    e.save();
    let exhausted = e.sync(&instance(1), &one, NOW);
    check(
        "slot-reservations-exhausted",
        exhausted["slots"] == "failed"
            && exhausted["slots_error"] == "send reservations exhausted"
            && e.fake.slot_puts.is_empty()
            && e.state.slots_failures == 0
            && exhausted["reservations_left"] == 0
            && ids(&exhausted, "deliver") == [rid(1)],
    );

    let mut e = editor();
    sync_status(&mut e, "idle", NOW);
    e.state.reservations = LIMIT;
    e.save();
    let touched = sync_status(&mut e, "working", NOW + MACHINE_TOUCH_MS);
    check(
        "exhausted-machine-touch",
        touched["slots"] == "failed"
            && touched["slots_error"] == "send reservations exhausted"
            && e.fake.slot_puts.len() == 3
            && e.fake.slot_puts[2] == e.fake.slot_puts[1]
            && e.state.slots["machine"].written_ms == NOW + MACHINE_TOUCH_MS
            && e.state.reservations == LIMIT
            && e.state.slots_failures == 0,
    );
    let two = [thread(1), thread(2)];
    let early = e.sync(&instance(1), &two, NOW + 2 * MACHINE_TOUCH_MS - 1);
    check(
        "exhausted-no-touch-before-due",
        early["slots"] == "failed" && e.fake.slot_puts.len() == 3,
    );
    let both = e.sync(&instance(1), &two, NOW + 2 * MACHINE_TOUCH_MS);
    check(
        "exhausted-changed-machine-touch-saved",
        both["slots"] == "failed"
            && both["slots_error"] == "send reservations exhausted"
            && e.fake.slot_puts.len() == 4
            && e.fake.slot_puts[3] == e.fake.slot_puts[1]
            && e.state.reservations == LIMIT,
    );

    let mut e = editor();
    let late = MAX_SENT_AT + 1;
    let report = e.sync(&instance(1), &one, late);
    check(
        "slot-encode-failed",
        report["slots"] == "failed"
            && report["slots_error"]
                .as_str()
                .is_some_and(|error| error.starts_with("slot envelope encoding failed: "))
            && e.fake.slot_puts.is_empty()
            && e.state.reservations == 1
            && e.state.slots_failures == 1
            && e.state.slots_retry_ms == late + SLOT_RETRY_FIRST_MS,
    );

    let mut e = editor();
    e.state.inbox.push(
        json!({"type":"session.send","id":rid(1),"thread":"bad","at":NOW,"body":{"text":"x"}}),
    );
    e.state.deliveries.insert(
        rid(1),
        Delivery {
            sent_at: NOW,
            state: DeliveryState::New,
        },
    );
    e.save();
    let result = e.sync_with(registration(&instance(1), vec![]), NOW, &no_stat);
    check(
        "slot-saved-before-error",
        result.is_err_and(|error| error.to_string() == "invalid saved inbox record")
            && e.fake.slot_puts.len() == 2
            && e.state.slots["sessions"].written_ms == NOW,
    );
}

#[test]
fn sync_leave_pending_and_counts() {
    let mut e = editor();
    e.sync(&instance(1), &[thread(1)], NOW);
    let leave = json!({"instance":instance(1),"pid":own_pid(),"sessions":[],"leave":true});
    let left = e.sync_with(leave.clone(), NOW + HOLD_MS, &no_stat).unwrap();
    check(
        "leave-output",
        left == json!({"status":"ok","slots":"sent","cut":[]}),
    );
    check(
        "leave-sections-empty",
        e.section("sessions").body == object(json!({"items":[],"cut":0}))
            && e.section("machine").body
                == object(
                    json!({"host":"testhost","instances":[],"system":{"cores":1},"live":true}),
                )
            && e.state.instances.is_empty(),
    );
    check(
        "leave-unknown-id-ignored",
        e.sync_with(leave.clone(), NOW + HOLD_MS + 1, &no_stat)
            .is_ok_and(|report| report["slots"] == "unchanged"),
    );
    e.sync(&instance(1), &[thread(1)], NOW + 2 * HOLD_MS);
    e.fake.slot_status.push_back(Ok(503));
    let failed = e.sync_with(leave, NOW + 3 * HOLD_MS, &no_stat).unwrap();
    check(
        "leave-slots-error",
        failed
            == json!({"status":"ok","slots":"failed","slots_error":"relay slot write returned 503","cut":[]}),
    );

    let mut e = editor();
    let note = json!([{"type":"note","body":{"text":"x"}}]);
    e.fake.put_limit = 0;
    e.send(note.clone(), NOW).unwrap();
    e.fake.put_limit = usize::MAX;
    let report = e.sync(&instance(1), &[], NOW + QUEUE_RETRY_MS);
    check(
        "sync-submits-pending",
        report["pending"] == 0 && e.state.pending.is_empty() && e.fake.accepted.len() == 1,
    );
    check(
        "sync-pending-before-slots",
        e.fake.order == ["put", "put", "slot", "slot"],
    );
    e.fake.put_limit = e.fake.puts.len();
    let full_at = NOW + QUEUE_RETRY_MS + 1;
    e.send(note.clone(), full_at).unwrap();
    e.send(note, full_at + 1).unwrap();
    let attempts = e.fake.puts.len();
    let stuck = e.sync(&instance(1), &[], full_at + QUEUE_RETRY_MS);
    check(
        "sync-pending-failure",
        stuck["status"] == "ok"
            && stuck["pending"] == 2
            && e.fake.puts.len() == attempts + 1
            && e.pending_seqs() == [4, 5],
    );
    e.state.pruned_new = 2;
    e.state.stale_seq = 3;
    e.state.dropped = 4;
    e.save();
    let counted = e.sync(&instance(1), &[], NOW + 4);
    let loaded = e.store.load().unwrap();
    check(
        "counter-reset-saved",
        counted["pruned_new"] == 2
            && counted["stale_seq"] == 3
            && counted["dropped"] == 4
            && loaded.pruned_new == 0
            && loaded.stale_seq == 0
            && loaded.dropped == 0,
    );
    let next = e.sync(&instance(1), &[], NOW + 5);
    check(
        "counter-reset-next-zero",
        next["pruned_new"] == 0 && next["stale_seq"] == 0 && next["dropped"] == 0,
    );
}

fn titled(n: u32, title: &str, open: u32, parent: bool) -> Value {
    let requests: Vec<String> = (0..open).map(|k| rid(n * 100 + k)).collect();
    let mut value =
        json!({"thread":thread(n),"title":title,"status":"working","as_of":NOW,"open":requests});
    if parent {
        value["parent"] = thread(1000 + n).into();
    }
    value
}

fn titles(e: &Side) -> Vec<String> {
    e.items()
        .iter()
        .map(|item| item["title"].as_str().unwrap().to_owned())
        .collect()
}

#[test]
fn sessions_section_fits() {
    let mut e = editor();
    let sync = |e: &mut Side, sessions: Vec<Value>, now: u64| {
        e.sync_with(registration(&instance(1), sessions), now, &no_stat)
            .unwrap()
    };
    let fitted = |e: &Side| section_len(&e.section("sessions")).unwrap();
    sync(
        &mut e,
        vec![
            titled(1, "b", 0, false),
            titled(2, "A", 0, false),
            titled(3, "a", 0, false),
            titled(4, "line\nbreak", 0, false),
            titled(5, "\u{1}", 0, false),
        ],
        NOW,
    );
    check("sessions-sorted", titles(&e)[..3] == ["A", "a", "b"]);
    check("title-clean", titles(&e)[3..] == ["line break", "Untitled"]);
    let quoted = (0..64)
        .map(|n| titled(n, &"\"".repeat(256), 0, false))
        .collect();
    sync(&mut e, quoted, NOW + HOLD_MS);
    check(
        "quoted-titles-fit",
        titles(&e).len() == 64
            && titles(&e).iter().all(|title| title.len() == 256)
            && e.section("sessions").body["cut"] == 0,
    );
    let long = (0..64)
        .map(|n| titled(n, &"€".repeat(4096), 0, false))
        .collect();
    sync(&mut e, long, NOW + 2 * HOLD_MS);
    check(
        "long-titles-cut",
        titles(&e)
            .iter()
            .all(|title| title.len() == 255 && title.chars().all(|c| c == '€')),
    );
    let open = (0..64)
        .map(|n| titled(n, &"\"".repeat(256), 4, false))
        .collect();
    sync(&mut e, open, NOW + 3 * HOLD_MS);
    let shortened = titles(&e);
    check(
        "shorten-keeps-items",
        shortened.len() == 64 && e.section("sessions").body["cut"] == 0,
    );
    check(
        "shorten-longest",
        shortened
            .iter()
            .all(|title| title.len() == shortened[0].len())
            && (MIN_TITLE..MAX_TITLE).contains(&shortened[0].len()),
    );
    check(
        "shorten-maximal",
        fitted(&e) <= MAX_PAYLOAD && fitted(&e) + 64 * 2 > MAX_PAYLOAD,
    );
    let mixed = (0..32)
        .map(|n| titled(n, &format!("short {n}"), 8, false))
        .chain((32..64).map(|n| titled(n, &"\"".repeat(256), 8, false)))
        .collect();
    sync(&mut e, mixed, NOW + 4 * HOLD_MS);
    let mixed_titles = titles(&e);
    let cut_titles: Vec<&String> = mixed_titles
        .iter()
        .filter(|title| title.starts_with('"'))
        .collect();
    check(
        "shorten-only-longest",
        mixed_titles.len() == 64
            && (0..32).all(|n| mixed_titles.contains(&format!("short {n}")))
            && cut_titles.len() == 32
            && cut_titles
                .iter()
                .all(|title| title.len() == cut_titles[0].len())
            && (9..MAX_TITLE).contains(&cut_titles[0].len())
            && fitted(&e) <= MAX_PAYLOAD,
    );
    let euro = (0..64)
        .map(|n| titled(n, &"€".repeat(85), 10, false))
        .collect();
    sync(&mut e, euro, NOW + 5 * HOLD_MS);
    check(
        "shorten-char-boundary",
        titles(&e).len() == 64
            && titles(&e).iter().all(|title| {
                title.len() % 3 == 0
                    && (3..255).contains(&title.len())
                    && title.chars().all(|c| c == '€')
            }),
    );
    let heavy: Vec<Value> = (0..64)
        .map(|n| titled(n, &"€".repeat(85), 16, true))
        .collect();
    let report = sync(&mut e, heavy.clone(), NOW + 6 * HOLD_MS);
    let items = e.items();
    check(
        "overflow-items-cut",
        items.len() < 64
            && e.section("sessions").body["cut"] == 64 - items.len()
            && titles(&e).iter().all(|title| title == "€"),
    );
    check(
        "overflow-fits",
        fitted(&e) <= MAX_PAYLOAD
            && fitted(&e) + serde_json::to_vec(&items[0]).unwrap().len() + 1 > MAX_PAYLOAD,
    );
    check(
        "overflow-output-cut-empty",
        report["cut"] == json!([]) && report["slots"] == "sent",
    );
    let absent = (0..64)
        .find(|n| items.iter().all(|item| item["thread"] != thread(*n)))
        .unwrap();
    e.push(1, NOW, &[send_record(1, absent, "hi")]);
    e.receive();
    let delivered = sync(&mut e, heavy, NOW + 6 * HOLD_MS + 1);
    check(
        "overflow-thread-still-owned",
        ids(&delivered, "deliver") == [rid(1)],
    );
}

#[test]
fn sync_delivers_records() {
    let mut e = editor();
    e.sync(&instance(1), &[thread(1)], NOW);
    e.sync(&instance(2), &[thread(2), thread(1)], NOW);
    let mut first = send_record(1, 1, "hi");
    first["later"] = json!({"k":[1]});
    first["body"]["more"] = json!(true);
    let answer = json!({"type":"session.answer","id":rid(2),"thread":thread(1),"at":NOW,"body":{"request":rid(9),"index":2}});
    let unlisted = send_record(4, 9, "nobody");
    let reply_record = note_reply(5, &rid(60));
    let unknown = json!({"type":"future.kind","id":rid(6),"thread":thread(1),"at":NOW,"body":{}});
    let invalid =
        json!({"type":"session.send","id":rid(7),"thread":thread(1),"at":NOW,"body":{"text":5}});
    let outbound = json!({"type":"session.message","id":rid(8),"thread":thread(1),"at":NOW,"body":{"role":"user","text":"wrong way"}});
    e.push(
        1,
        NOW,
        &[
            first.clone(),
            answer.clone(),
            send_record(3, 2, "other"),
            unlisted.clone(),
            reply_record.clone(),
            unknown,
            invalid,
            outbound,
        ],
    );
    e.receive();
    check("stored-all-well-formed", e.state.inbox.len() == 8);
    check(
        "delivery-entries",
        e.state.deliveries.keys().cloned().collect::<Vec<_>>()
            == [rid(1), rid(2), rid(3), rid(4), rid(5)],
    );
    let one = e.sync(&instance(1), &[thread(1)], NOW + 1);
    check("deliver-records", one["deliver"] == json!([first, answer]));
    check(
        "undeliverable-unlisted",
        one["undeliverable"] == json!([{"record":unlisted,"reason":"unlisted"}]),
    );
    check(
        "deliver-states-saved",
        e.delivery_state(&rid(1)) == Some(DeliveryState::Delivered)
            && e.delivery_state(&rid(2)) == Some(DeliveryState::Delivered)
            && e.delivery_state(&rid(3)) == Some(DeliveryState::New)
            && e.delivery_state(&rid(4)) == Some(DeliveryState::Reported),
    );
    let again = e.sync(&instance(1), &[thread(1)], NOW + 2);
    check(
        "deliver-once",
        again["deliver"] == json!([])
            && again["undeliverable"] == json!([])
            && again["more"] == false,
    );
    let two = e.sync(&instance(2), &[thread(2), thread(1)], NOW + 3);
    check("route-first-owner", ids(&two, "deliver") == [rid(3)]);
    check(
        "note-reply-not-delivered",
        e.delivery_state(&rid(5)) == Some(DeliveryState::New),
    );
    let waiting = |list: Value| {
        let mut input = registration(&instance(1), vec![session(1)]);
        input["waiting"] = list;
        input
    };
    check(
        "waiting-accepted",
        e.sync_with(waiting(json!([rid(60)])), NOW + 4, &no_stat)
            .is_ok_and(|report| report["deliver"] == json!([])),
    );
    check("waiting-bad-id", e.refused(waiting(json!(["x"]))));
    check(
        "waiting-sixty-five",
        e.refused(waiting(json!(vec![rid(60); 65]))),
    );
    check("reply-answers", e.reply(&rid(60)) == reply_record);
    check(
        "reply-marks-answered",
        e.delivery_state(&rid(5)) == Some(DeliveryState::Answered),
    );
    check("reply-repeat", e.reply(&rid(60)) == reply_record);
    check("reply-no-match", e.reply(&rid(61)).is_null());
    e.push(
        2,
        NOW,
        &[
            note_reply(10, &rid(60)),
            json!({"type":"session.send","id":rid(11),"thread":thread(1),"at":NOW,"body":{"text":"x","reply":rid(62)}}),
            json!({"type":"note.reply","id":rid(13),"at":NOW,"body":{"text":"x".repeat(MAX_TEXT + 1),"reply":rid(63)}}),
        ],
    );
    e.receive();
    check("reply-earliest", e.reply(&rid(60))["id"] == rid(5));
    check("reply-ignores-other-types", e.reply(&rid(62)).is_null());
    check("reply-ignores-invalid-body", e.reply(&rid(63)).is_null());
    e.push(3, NOW + CLOCK_WINDOW_MS, &[send_record(20, 1, "edge")]);
    e.push(
        4,
        NOW + CLOCK_WINDOW_MS + 1,
        &[send_record(21, 1, "future")],
    );
    e.push(5, NOW - CLOCK_WINDOW_MS - 1, &[send_record(22, 1, "past")]);
    e.receive();
    let clock = e.sync(&instance(1), &[thread(1)], NOW);
    check(
        "clock-boundary-delivered",
        ids(&clock, "deliver") == [rid(11), rid(20)],
    );
    check(
        "clock-undeliverable",
        ids(&clock, "undeliverable") == [rid(21), rid(22)]
            && clock["undeliverable"]
                .as_array()
                .unwrap()
                .iter()
                .all(|entry| entry["reason"] == "clock"),
    );
}

#[test]
fn sync_routes_beyond_the_cap() {
    let mut e = editor();
    let one: Vec<String> = (0..40).map(thread).collect();
    let two: Vec<String> = (40..70).map(thread).collect();
    e.sync(&instance(1), &one, NOW);
    let capped = e.sync(&instance(2), &two, NOW + HOLD_MS);
    check(
        "route-cut-list",
        capped["cut"] == json!((64..70).map(thread).collect::<Vec<_>>()),
    );
    check(
        "section-cut-count",
        e.section("sessions").body["cut"] == 6 && e.items().len() == 64,
    );
    e.push(
        1,
        NOW,
        &[send_record(1, 65, "beyond"), send_record(2, 41, "within")],
    );
    e.receive();
    let report = e.sync(&instance(2), &two, NOW + HOLD_MS + 1);
    check(
        "route-cut-undeliverable",
        ids(&report, "deliver") == [rid(2)]
            && report["undeliverable"]
                == json!([{"record":send_record(1, 65, "beyond"),"reason":"cut"}]),
    );
    check(
        "input-sixty-five-sessions",
        e.refused(registration(
            &instance(3),
            (100..165).map(session).collect(),
        )),
    );
    let mut mirror = registration(&instance(2), (40..110).map(session).collect());
    mirror["mirror"] = json!(true);
    e.push(2, NOW, &[send_record(3, 66, "mirror")]);
    e.receive();
    let mirrored = e.sync_with(mirror, NOW + HOLD_MS + 2, &no_stat).unwrap();
    check(
        "mirror-owns-cut",
        ids(&mirrored, "deliver") == [rid(3)] && mirrored["cut"].as_array().unwrap().len() == 46,
    );
    e.state.instances[0].pid = dead_pid();
    e.save();
    e.push(3, NOW, &[send_record(4, 10, "orphan")]);
    e.receive();
    let orphan = e.sync(&instance(2), &two, NOW + HOLD_MS + 3);
    check(
        "route-dead-instance",
        e.state.instances.len() == 1
            && orphan["undeliverable"]
                == json!([{"record":send_record(4, 10, "orphan"),"reason":"unlisted"}]),
    );

    let mut e = editor();
    e.sync(&instance(1), &[thread(1)], NOW);
    let list: Vec<Value> = (0..20).map(|n| send_record(n, 1, "x")).collect();
    e.push(1, NOW, &list);
    e.receive();
    let first = e.sync(&instance(1), &[thread(1)], NOW + 1);
    check(
        "page-first",
        ids(&first, "deliver") == (0..16).map(rid).collect::<Vec<_>>() && first["more"] == true,
    );
    let second = e.sync(&instance(1), &[thread(1)], NOW + 2);
    check(
        "page-second",
        ids(&second, "deliver") == (16..20).map(rid).collect::<Vec<_>>() && second["more"] == false,
    );
}

#[test]
fn sync_registration() {
    let mut e = editor();
    let input = |sessions: Value, extra: Value| {
        let mut value = json!({"instance":instance(1),"pid":own_pid(),"sessions":sessions});
        value.as_object_mut().unwrap().extend(object(extra));
        value
    };
    let one = |change: Value| {
        let mut entry = session(1);
        entry.as_object_mut().unwrap().extend(object(change));
        json!([entry])
    };
    let plain = |n: u32| registration(&instance(n), vec![]);
    check(
        "register-pid-zero",
        e.refused(input(json!([]), json!({"pid":0}))),
    );
    check(
        "register-pid-negative",
        e.refused(input(json!([]), json!({"pid":-4}))),
    );
    check(
        "input-pid-above-i32",
        e.refused(input(json!([]), json!({"pid":2_147_483_648u64}))),
    );
    check(
        "register-leave-sessions",
        e.sync_with(input(one(json!({})), json!({"leave":true})), NOW, &no_stat)
            .is_err_and(|error| error.to_string() == "leave requires empty sessions and waiting"),
    );
    check(
        "register-duplicate-thread",
        e.sync_with(
            input(json!([session(1), session(1)]), json!({})),
            NOW,
            &no_stat,
        )
        .is_err_and(|error| error.to_string() == "sync sessions repeat a thread"),
    );
    check(
        "register-unknown-member",
        e.refused(input(json!([]), json!({"extra":1}))),
    );
    check(
        "input-session-unknown-member",
        e.refused(input(one(json!({"extra":1})), json!({}))),
    );
    check(
        "input-bad-instance",
        e.refused(input(json!([]), json!({"instance":"x"}))),
    );
    check(
        "input-bad-thread",
        e.refused(input(one(json!({"thread":"x"})), json!({}))),
    );
    check(
        "input-bad-status",
        e.refused(input(one(json!({"status":"busy"})), json!({}))),
    );
    check(
        "input-missing-status",
        e.refused(input(
            json!([{"thread":thread(1),"title":"t","as_of":NOW}]),
            json!({}),
        )),
    );
    check(
        "input-missing-as-of",
        e.refused(input(
            json!([{"thread":thread(1),"title":"t","status":"idle"}]),
            json!({}),
        )),
    );
    check(
        "input-parent-self",
        e.refused(input(one(json!({"parent":thread(1)})), json!({}))),
    );
    check(
        "input-null-parent",
        e.refused(input(one(json!({"parent":null})), json!({}))),
    );
    check(
        "input-open-seventeen",
        e.refused(input(one(json!({"open":vec![rid(1); 17]})), json!({}))),
    );
    check(
        "input-open-bad-id",
        e.refused(input(one(json!({"open":["x"]})), json!({}))),
    );
    check(
        "input-as-of-range",
        e.refused(input(one(json!({"as_of":MAX_SENT_AT + 1})), json!({}))),
    );
    check(
        "register-refusal-no-state",
        e.state.instances.is_empty() && e.fake.slot_puts.is_empty(),
    );
    let accepted = e.sync_with(
        input(
            one(json!({"parent":thread(2),"open":vec![rid(1); 16],"status":"unknown"})),
            json!({"cwd":"é".repeat(200),"waiting":[],"mirror":false,"leave":false}),
        ),
        NOW,
        &no_stat,
    );
    check(
        "input-optional-members",
        accepted.is_ok()
            && e.state.instances[0].sessions[0].parent == Some(thread(2))
            && e.state.instances[0].sessions[0]
                .open
                .as_ref()
                .is_some_and(|open| open.len() == 16),
    );
    check("input-cwd-cut", e.state.instances[0].cwd == "é".repeat(128));
    e.sync(&instance(1), &[], NOW);
    check(
        "register-empty-kept",
        e.state.instances.len() == 1 && e.state.instances[0].sessions.is_empty(),
    );
    e.sync_with(input(json!([]), json!({"leave":true})), NOW, &no_stat)
        .unwrap();
    check("register-leave", e.state.instances.is_empty());
    for n in 0..16 {
        e.sync(&instance(n), &[], NOW);
    }
    check(
        "register-seventeenth",
        e.sync_with(plain(16), NOW, &no_stat)
            .is_err_and(|error| error.to_string().contains("16 Neovim instances"))
            && e.state.instances.len() == 16,
    );
    let order: Vec<String> = e.state.instances.iter().map(|i| i.id.clone()).collect();
    e.sync_with(
        json!({"instance":instance(2),"pid":1,"sessions":[]}),
        NOW,
        &proc_stat,
    )
    .unwrap();
    check(
        "register-new-pid-keeps-position",
        e.state
            .instances
            .iter()
            .map(|i| i.id.clone())
            .collect::<Vec<_>>()
            == order
            && e.state.instances[2].pid == 1
            && e.state.instances[2].start == proc_stat(1).as_deref().and_then(start_time),
    );
    e.state.instances[2].pid = own_pid() as i32;
    e.state.instances[2].start = None;
    e.state.instances[3].start = Some(1);
    e.save();
    e.sync_with(plain(0), NOW, &no_stat).unwrap();
    check(
        "register-unreadable-stat-kept",
        e.state.instances.len() == 16,
    );
    e.sync_with(plain(0), NOW, &proc_stat).unwrap();
    check(
        "register-start-mismatch-pruned",
        e.state.instances.len() == 15 && e.state.instances.iter().all(|i| i.id != instance(3)),
    );
    check(
        "register-start-recorded",
        e.state.instances[0].start == proc_stat(own_pid() as i32).as_deref().and_then(start_time)
            && e.state.instances[0].start.is_some()
            && e.state.instances[1..].iter().all(|i| i.start.is_none()),
    );
    let count = e.state.instances.len();
    e.sync_with(
        registration(&instance(20), vec![session(1)]),
        NOW,
        &proc_stat,
    )
    .unwrap();
    check(
        "register-same-process-replaced",
        e.state.instances.len() == count
            && e.state.instances[0].id == instance(20)
            && e.state.instances[0].sessions.len() == 1
            && e.state.instances.iter().all(|i| i.id != instance(0)),
    );
    e.sync_with(plain(21), NOW, &no_stat).unwrap();
    check(
        "register-unknown-start-not-replaced",
        e.state.instances.len() == count + 1 && e.state.instances[0].id == instance(20),
    );
    e.sync_with(plain(22), NOW, &proc_stat).unwrap();
    check(
        "register-replaced-at-limit",
        e.state.instances.len() == 16 && e.state.instances[0].id == instance(22),
    );
}

fn bulk(n: usize) -> String {
    format!("{:032x}", 0x10000 + n)
}

fn bulk_state(
    e: &mut Side,
    count: usize,
    text: &str,
    state_of: impl Fn(usize) -> Option<DeliveryState>,
) {
    for n in 0..count {
        let id = bulk(n);
        match state_of(n) {
            Some(state) => {
                e.state.inbox.push(json!({"type":"session.send","id":id,"thread":thread(1),"at":NOW,"body":{"text":text}}));
                e.state.deliveries.insert(
                    id,
                    Delivery {
                        sent_at: NOW,
                        state,
                    },
                );
            }
            None => e
                .state
                .inbox
                .push(json!({"type":"note","id":id,"at":NOW,"body":{"text":text}})),
        }
    }
    e.state.seq = count as u64;
    e.save();
}

fn inbox_size(state: &State) -> usize {
    state
        .inbox
        .iter()
        .map(|record| serde_json::to_vec(record).unwrap().len() + 1)
        .sum()
}

#[test]
fn replay_after_prune_is_dropped() {
    let mut e = editor();
    let heads = e.push(5, NOW, &[send_record(1, 1, "one")]);
    e.receive();
    e.state.inbox.clear();
    e.state.deliveries.clear();
    e.state.batch.clear();
    e.save();
    e.fake.queue.push_back(heads[0].clone());
    e.receive();
    check(
        "seq-replay-after-prune",
        e.state.inbox.is_empty() && e.fake.queue.is_empty() && e.state.stale_seq == 1,
    );
}

#[test]
fn prunes_at_count_bound() {
    let mut e = editor();
    bulk_state(&mut e, RECORD_LIMIT, "x", |n| match n {
        1 => Some(DeliveryState::Delivered),
        _ => Some(DeliveryState::New),
    });
    let seq = RECORD_LIMIT as u64;
    e.push(seq + 1, NOW, &[send_record(0x601, 1, "new")]);
    e.receive();
    check(
        "prune-count-oldest-delivered",
        e.state.inbox.len() == RECORD_LIMIT
            && e.state.inbox[0]["id"] == bulk(0)
            && e.state.inbox[1]["id"] == bulk(2)
            && !e.state.deliveries.contains_key(&bulk(1))
            && e.state.pruned_new == 0,
    );
    e.push(seq + 2, NOW, &[send_record(0x602, 1, "newer")]);
    e.receive();
    check(
        "prune-count-new-last",
        e.state.inbox.len() == RECORD_LIMIT
            && e.state.inbox[0]["id"] == bulk(2)
            && e.state.pruned_new == 1,
    );
    let report = e.sync(&instance(1), &[], NOW);
    check(
        "prune-new-reported",
        report["pruned_new"] == 1 && e.state.pruned_new == 0,
    );
    for delivery in e.state.deliveries.values_mut() {
        delivery.state = DeliveryState::New;
    }
    for (offset, delivery_state) in [(3, DeliveryState::Answered), (5, DeliveryState::Reported)] {
        e.state.deliveries.get_mut(&bulk(offset)).unwrap().state = delivery_state;
    }
    e.save();
    e.push(seq + 3, NOW, &[send_record(0x603, 1, "later")]);
    e.push(seq + 4, NOW, &[send_record(0x604, 1, "later")]);
    e.receive();
    check(
        "prune-count-answered-reported",
        e.state.inbox.len() == RECORD_LIMIT
            && e.state.inbox[0]["id"] == bulk(2)
            && e.state.inbox[1]["id"] == bulk(4)
            && e.state.inbox[2]["id"] == bulk(6)
            && e.state.pruned_new == 0,
    );
}

fn size_bound_editor(
    state_of: impl Fn(usize) -> Option<DeliveryState>,
) -> (Side, String, usize, usize) {
    let mut e = editor();
    let text = "\0".repeat(8000);
    let incoming = serde_json::to_vec(&send_record(0, 1, &text)).unwrap().len() + 1;
    let count = INBOX_BUDGET / incoming;
    bulk_state(&mut e, count, &text, state_of);
    (e, text, incoming, count)
}

#[test]
fn prunes_at_size_bound() {
    let (mut e, text, _, count) = size_bound_editor(|n| (n != 1).then_some(DeliveryState::New));
    e.state.inbox[1]["body"]["text"] = json!("\0".repeat(8100));
    e.save();
    e.push(count as u64 + 1, NOW, &[send_record(0x701, 1, &text)]);
    e.receive();
    check(
        "prune-size-other-first",
        e.state.inbox.len() == count
            && e.state.inbox[0]["id"] == bulk(0)
            && e.state.inbox[1]["id"] == bulk(2)
            && e.state.inbox.last().unwrap()["id"] == rid(0x701)
            && e.state.pruned_new == 0,
    );
}

#[test]
fn prunes_two_records_in_one_receive() {
    let (mut e, text, _, count) = size_bound_editor(|_| Some(DeliveryState::New));
    let first = e.push(count as u64 + 1, NOW, &[send_record(0x711, 1, &text)]);
    e.push(
        count as u64 + 1 + first.len() as u64,
        NOW,
        &[send_record(0x712, 1, &text)],
    );
    e.receive();
    check(
        "prune-size-two-records",
        e.state.inbox.len() == count
            && e.state.pruned_new == 2
            && e.state.inbox[0]["id"] == bulk(2)
            && e.inbox_ids()[count - 2..] == [rid(0x711), rid(0x712)],
    );
}

#[test]
fn size_bound_exact_fit_keeps_records() {
    let (mut e, text, incoming, count) = size_bound_editor(|_| Some(DeliveryState::New));
    let keep = count - 1;
    e.state.inbox.truncate(keep);
    let kept: Vec<String> = e.inbox_ids();
    e.state.deliveries.retain(|id, _| kept.contains(id));
    let mut spare = INBOX_BUDGET - (keep + 1) * incoming;
    for record in e.state.inbox.iter_mut() {
        let extra = spare.min(MAX_TEXT - 8000);
        record["body"]["text"] = json!(format!("{text}{}", "a".repeat(extra)));
        spare -= extra;
    }
    e.save();
    e.push(count as u64 + 1, NOW, &[send_record(0x720, 1, &text)]);
    e.receive();
    check(
        "prune-size-exact-fit",
        spare == 0
            && e.state.inbox.len() == keep + 1
            && inbox_size(&e.state) == INBOX_BUDGET
            && e.state.pruned_new == 0,
    );
}

#[test]
fn prunes_delivered_at_size_bound() {
    let (mut e, text, _, count) = size_bound_editor(|n| {
        Some(if n == 1 {
            DeliveryState::Delivered
        } else {
            DeliveryState::New
        })
    });
    e.push(count as u64 + 1, NOW, &[send_record(0x702, 1, &text)]);
    e.receive();
    check(
        "prune-size-delivered-entry",
        e.state.inbox.len() == count
            && !e.inbox_ids().contains(&bulk(1))
            && !e.state.deliveries.contains_key(&bulk(1))
            && e.state.deliveries.len() == count
            && e.state.pruned_new == 0,
    );
}

#[test]
fn pending_does_not_prune_inbox() {
    let mut e = editor();
    bulk_state(&mut e, 10, "x", |_| None);
    for n in 0..RECORD_LIMIT {
        e.state.pending.push(Pending {
            id: format!("{n:032x}"),
            envelope: "e".repeat(16_500),
        });
    }
    e.save();
    e.push(11, NOW, &[send_record(0x801, 1, "x")]);
    e.receive();
    check(
        "prune-pending-ignored",
        e.store.load().unwrap().inbox.len() == 11,
    );
}

fn refusal<T>(result: Result<T>) -> Option<(i32, String)> {
    result
        .err()
        .map(|error| (exit_status(error.as_ref()), error.to_string()))
}

fn status<T>(result: Result<T>) -> Option<i32> {
    refusal(result).map(|(status, _)| status)
}

#[test]
fn send_rejects_input_with_status_two() {
    let mut e = editor();
    let initial = fs::read(e.store.dir.join("state.json")).unwrap();
    let raw = |e: &mut Side, bytes: &[u8]| {
        let result = send(&e.store, &mut e.state, &mut e.fake, bytes, NOW);
        e.reload();
        status(result)
    };
    let note = json!({"type":"note","body":{"text":"x"}});
    check("reject-not-json", raw(&mut e, b"[{") == Some(2));
    check(
        "reject-not-utf8",
        raw(
            &mut e,
            b"[{\"type\":\"note\",\"body\":{\"text\":\"\xff\"}}]",
        ) == Some(2),
    );
    check(
        "reject-not-array",
        status(e.send(note.clone(), NOW)) == Some(2),
    );
    check(
        "reject-empty-array",
        refusal(e.send(json!([]), NOW)) == Some((2, "send requires 1 to 64 records".into())),
    );
    check(
        "reject-sixty-five",
        status(e.send(Value::Array(vec![note.clone(); 65]), NOW)) == Some(2),
    );
    check(
        "reject-record-rule",
        refusal(e.send(
            json!([{"type":"session.message","thread":thread(1),"body":{"role":"system","text":"x"}}]),
            NOW,
        )) == Some((
            2,
            "record 1 of type session.message breaks the record rules".into(),
        )),
    );
    check(
        "reject-role-rule",
        refusal(e.send(json!([inputs_to_editor()[0]]), NOW))
            == Some((2, "the editor role does not send session.send".into())),
    );
    check(
        "reject-repeat-id",
        status(e.send(
            json!([{"type":"note","id":rid(1),"body":{"text":"x"}},{"type":"note","id":rid(1),"body":{"text":"y"}}]),
            NOW,
        )) == Some(2),
    );
    check(
        "reject-stream-limit",
        refusal(e.send(
            json!([{"type":"note","body":{"text":"x".repeat(MAX_STREAM)}}]),
            NOW,
        )) == Some((2, "records exceed the stream limits".into())),
    );
    let quotes = json!({"type":"note","body":{"text":"\"".repeat(170_000)}});
    check(
        "reject-seventeen-chunks",
        serde_json::to_vec(&quotes).unwrap().len() + 100 < MAX_STREAM
            && refusal(e.send(json!([quotes]), NOW))
                == Some((2, "records exceed the stream limits".into())),
    );
    check(
        "reject-note-thread",
        refusal(e.send(
            json!([note, {"type":"note","thread":thread(1),"body":{"text":"x"}}]),
            NOW,
        )) == Some((2, "record 2 of type note must not carry thread".into())),
    );
    check(
        "reject-stores-nothing",
        fs::read(e.store.dir.join("state.json")).unwrap() == initial && e.fake.puts.is_empty(),
    );
    let mut a = app();
    check(
        "reject-app-two-chunks",
        refusal(a.send(
            json!([{"type":"org.custom","body":{"text":"x".repeat(50_000)}}]),
            NOW,
        )) == Some((2, "the app role sends at most one chunk per call".into())),
    );
    check(
        "reject-oversize-stdin",
        refusal(within_limit("send", vec![b' '; MAX_INPUT + 1]))
            == Some((2, "stdin exceeds 1 MiB".into())),
    );
    check(
        "stdin-at-limit",
        within_limit("send", vec![b' '; MAX_INPUT]).is_ok_and(|bytes| bytes.len() == MAX_INPUT),
    );
    check(
        "oversize-other-commands-status-one",
        ["init", "retry", "sync"].into_iter().all(|command| {
            refusal(within_limit(command, vec![b' '; MAX_INPUT + 1]))
                == Some((1, "stdin exceeds 1 MiB".into()))
        }),
    );
    check(
        "sync-refusal-status-one",
        status(e.sync_with(json!({}), NOW, &no_stat)) == Some(1),
    );
    check(
        "thread-kept-on-other-types",
        e.send(
            json!([{"type":"org.custom","thread":thread(1),"body":{}}]),
            NOW,
        )
        .is_ok_and(|report| report["status"] == "sent")
            && records(&e.sent_chunks()[0].data).unwrap()[0]["thread"] == thread(1),
    );
    check(
        "encode-failure-status-one",
        status(e.send(
            json!([{"type":"note","at":1,"body":{"text":"x"}}]),
            MAX_SENT_AT + 1,
        )) == Some(1),
    );
    e.state.reservations = LIMIT;
    e.save();
    check(
        "bound-failure-status-one",
        status(e.send(json!([note.clone()]), NOW)) == Some(1),
    );

    let mut e = editor();
    let sixteen = json!([{"type":"note","body":{"text":"\"".repeat(160_000)}}]);
    check(
        "sixteen-chunks-accepted",
        e.send(sixteen, NOW)
            .is_ok_and(|report| report["status"] == "sent")
            && e.sent_chunks().len() == 16,
    );

    let mut e = editor();
    for n in 0..RECORD_LIMIT {
        e.state.pending.push(Pending {
            id: format!("{n:032x}"),
            envelope: "e".into(),
        });
    }
    e.save();
    let full = fs::read(e.store.dir.join("state.json")).unwrap();
    check(
        "pending-bound-status-one",
        refusal(e.send(json!([note.clone()]), NOW))
            == Some((
                1,
                "send reservation or pending bound reached; provision a new pair".into(),
            ))
            && fs::read(e.store.dir.join("state.json")).unwrap() == full
            && e.state.reservations == 0
            && e.fake.puts.is_empty(),
    );
    e.state.pending.pop();
    e.save();
    e.fake.put_limit = 0;
    check(
        "pending-bound-last-entry-accepted",
        e.send(json!([note]), NOW)
            .is_ok_and(|report| report["status"] == "queued" && report["pending"] == RECORD_LIMIT)
            && e.state.reservations == 1,
    );
}

#[test]
fn send_reserves_stream_with_one_save() {
    let stream = json!([{"type":"session.message","thread":thread(1),"body":{"role":"assistant","text":"x".repeat(100_000)}}]);
    let mut e = editor();
    let (result, saves) = e.send_failing_save(&stream, 2);
    check(
        "stream-save-failure",
        refusal(result) == Some((1, "test save failure".into())) && saves == 2,
    );
    check(
        "stream-not-partly-pending",
        e.state.pending.is_empty() && e.fake.puts.is_empty(),
    );
    check("stream-reserved-together", e.state.reservations == 3);
}

#[test]
fn send_refuses_before_reserving_at_state_size_bound() {
    let stream = json!([{"type":"session.message","thread":thread(1),"body":{"role":"assistant","text":"x".repeat(100_000)}}]);
    let fill = |e: &mut Side, room: usize| {
        e.state.inbox = vec![json!({"type":"note","id":rid(1),"at":NOW,"body":{"text":""}})];
        let used = serde_json::to_vec(&e.state).unwrap().len();
        e.state.inbox[0]["body"]["text"] = "x".repeat(STATE_LIMIT as usize - used - room).into();
        e.save();
    };
    let mut e = editor();
    fill(&mut e, 3 * PENDING_ROOM + 63);
    let before = fs::read(e.store.dir.join("state.json")).unwrap();
    let result = e.send(stream, NOW);
    check(
        "send-size-bound-status-one",
        refusal(result) == Some((1, "state exceeds size bound".into())),
    );
    check(
        "send-size-bound-no-reservation",
        e.state.reservations == 0
            && fs::read(e.store.dir.join("state.json")).unwrap() == before
            && e.fake.puts.is_empty(),
    );
    fill(&mut e, PENDING_ROOM + 64);
    check(
        "send-size-bound-exact-fit",
        e.send(json!([{"type":"note","body":{"text":"x"}}]), NOW)
            .is_ok_and(|report| report["status"] == "sent")
            && e.state.reservations == 1,
    );
}

#[test]
fn send_fails_when_save_after_put_fails() {
    let mut e = editor();
    let (result, saves) = e.send_failing_save(&json!([{"type":"note","body":{"text":"x"}}]), 3);
    check(
        "send-submit-save-failure-status-one",
        refusal(result) == Some((1, "test save failure".into())) && saves == 3,
    );
    check(
        "send-submit-save-failure-keeps-disk-pending",
        e.fake.accepted.len() == 1 && e.state.pending.len() == 1 && e.state.reservations == 1,
    );
}

#[test]
fn save_failure_removes_temporary_file() {
    let e = editor();
    let target = e.store.dir.join("state.json");
    fs::remove_file(&target).unwrap();
    fs::create_dir(&target).unwrap();
    let failed = e.store.save(&e.state).is_err();
    let mut names: Vec<String> = fs::read_dir(&e.store.dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    check(
        "save-failure-removes-temporary-file",
        failed && names == ["lock", "state.json"],
    );
}

#[test]
fn host_is_cut_at_character_boundary() {
    let mut long = vec![b'a'; 254];
    long.extend("é".as_bytes());
    check(
        "host-cut-at-char-boundary",
        long.len() == 256 && host_from(&long) == "a".repeat(254),
    );
    check(
        "host-at-limit-kept",
        host_from(&[b'a'; 255]) == "a".repeat(255) && host_from(&[b'a'; 256]) == "a".repeat(255),
    );
    check("host-ends-at-nul", host_from(b"host\0rest") == "host");
}

#[test]
fn sync_writes_slots_while_mailbox_is_full() {
    let mut e = editor();
    e.fake.put_limit = 0;
    e.send(json!([{"type":"note","body":{"text":"x"}}]), NOW)
        .unwrap();
    let step = 30_000;
    let calls = 2 * HOUR / step;
    let reports: Vec<Value> = (0..=calls)
        .map(|n| {
            let status = if n / 20 % 2 == 0 {
                "working"
            } else {
                "blocked"
            };
            sync_status(&mut e, status, NOW + n * step)
        })
        .collect();
    let machine: Vec<_> = e.fake.slot_puts.iter().filter(|put| put.0 == 1).collect();
    check(
        "full-mailbox-slot-writes-continue",
        sessions_puts(&e) == 13
            && reports
                .iter()
                .step_by(20)
                .all(|report| report["slots"] == "sent")
            && e.items()[0]["status"] == "working"
            && e.state.slots["sessions"].written_ms == NOW + 2 * HOUR,
    );
    check(
        "full-mailbox-machine-touch",
        machine.len() == 121
            && machine.iter().all(|put| *put == machine[0])
            && e.state.slots["machine"].written_ms == NOW + 2 * HOUR,
    );
    check(
        "full-mailbox-no-slot-backoff",
        reports.iter().all(|report| {
            (report["slots"] == "sent" || report["slots"] == "unchanged")
                && report.get("slots_error").is_none()
        }) && e.state.slots_failures == 0
            && e.state.slots_retry_ms == 0,
    );
    check(
        "full-mailbox-pending-reported",
        reports.iter().all(|report| report["pending"] == 1)
            && e.fake.puts.len() == 241
            && e.fake.puts.iter().all(|put| *put == e.fake.puts[0])
            && e.fake.accepted.is_empty(),
    );
    check(
        "full-mailbox-reservations",
        e.state.reservations == 15 && reports[reports.len() - 1]["reservations_left"] == LIMIT - 15,
    );
}

#[test]
fn section_sent_at_survives_dropped_slot_entry() {
    let mut e = editor();
    let supplied = json!({"instance":instance(1),"pid":own_pid(),"sessions":[],"sections":{"org.example":{"a":1}}});
    e.sync_with(supplied.clone(), NOW, &no_stat).unwrap();
    let first = e.section("org.example").sent_at;
    e.sync(&instance(1), &[], NOW + SLOT_EXPIRY_MS);
    check(
        "sent-at-kept-after-slot-entry-dropped",
        first == NOW
            && !e.state.slots.contains_key("org.example")
            && e.state.section_sent_at["org.example"] == first,
    );
    e.sync_with(supplied, NOW - HOUR, &no_stat).unwrap();
    check(
        "sent-at-rises-after-dropped-slot-entry",
        e.section("org.example").sent_at == first + 1
            && e.state.section_sent_at["org.example"] == first + 1,
    );
    for n in 0..MAX_SENT_AT_NAMES as u64 - 2 {
        remember_sent_at(&mut e.state, &format!("org.n{n}"), n);
    }
    let names = |e: &Side| e.state.section_sent_at.len();
    check(
        "sent-at-names-capped",
        names(&e) == MAX_SENT_AT_NAMES
            && !e.state.section_sent_at.contains_key("org.n0")
            && e.state.section_sent_at.contains_key("org.n1")
            && ["sessions", "machine", "org.example"]
                .into_iter()
                .all(|name| e.state.section_sent_at.contains_key(name)),
    );
    e.save();
    let mut saved = state_file(&e.store);
    check("sent-at-names-load", e.store.load().is_ok());
    saved["section_sent_at"]["org.extra"] = json!(1);
    write_state(&e.store, &saved);
    check("sent-at-names-load-bound", e.store.load().is_err());
    saved["section_sent_at"] = json!({"Bad Name": 1});
    write_state(&e.store, &saved);
    check("sent-at-names-load-name", e.store.load().is_err());
    saved["section_sent_at"] = json!({"org.example": MAX_SENT_AT + 1});
    write_state(&e.store, &saved);
    check("sent-at-names-load-range", e.store.load().is_err());
}

#[test]
fn retry_without_pending_builds_no_relay() {
    let mut e = editor();
    let unbuilt = || -> Result<Fake> { Err("relay built".into()) };
    check(
        "retry-empty-no-relay",
        retry(&e.store, &mut e.state, unbuilt, NOW)
            .is_ok_and(|report| report == json!({"status":"sent","pending":0})),
    );
    e.fake.put_limit = 0;
    e.send(json!([{"type":"note","body":{"text":"x"}}]), NOW)
        .unwrap();
    check(
        "retry-pending-builds-relay",
        refusal(retry(&e.store, &mut e.state, unbuilt, NOW)) == Some((1, "relay built".into())),
    );
    let retried = retry(&e.store, &mut e.state, || Ok(Fake::new(&e.store)), NOW);
    check(
        "retry-pending-submits",
        retried.is_ok_and(|report| report == json!({"status":"sent","pending":0}))
            && e.store.load().unwrap().pending.is_empty(),
    );
}

fn status_input(status: &str) -> Value {
    json!({"instance":instance(1),"pid":own_pid(),"sessions":[{"thread":thread(1),"title":"Fix it","status":status,"as_of":NOW - 5,"open":[rid(9)]}]})
}

fn sync_status(e: &mut Side, status: &str, now: u64) -> Value {
    e.sync_with(status_input(status), now, &no_stat).unwrap()
}

fn sessions_puts(e: &Side) -> usize {
    e.fake.slot_puts.iter().filter(|put| put.0 == 0).count()
}

#[test]
fn sync_with_constant_as_of_takes_no_reservation() {
    let mut e = editor();
    let reports: Vec<Value> = (0..3)
        .map(|n| sync_status(&mut e, "working", NOW + n * 31_000))
        .collect();
    check(
        "constant-as-of-no-sessions-write",
        sessions_puts(&e) == 1 && reports[1]["slots"] == "unchanged",
    );
    check(
        "constant-as-of-machine-touch",
        reports[2]["slots"] == "sent"
            && e.fake.slot_puts.len() == 3
            && e.fake.slot_puts[2] == e.fake.slot_puts[1],
    );
    check(
        "constant-as-of-reservations",
        reports
            .iter()
            .all(|report| report["reservations_left"] == LIMIT - 2)
            && e.state.reservations == 2,
    );
}

#[test]
fn sync_clock_steps_back() {
    let mut e = editor();
    sync_status(&mut e, "working", NOW);
    let held = sync_status(&mut e, "blocked", NOW - 1000);
    check(
        "hold-clock-back",
        held["held_ms"] == 6000 && sessions_puts(&e) == 1 && e.state.reservations == 2,
    );
    let last = sync_status(&mut e, "blocked", NOW + HOLD_MS - 1);
    check(
        "hold-clock-back-last-millisecond",
        last["held_ms"] == 1 && sessions_puts(&e) == 1,
    );
    let written = sync_status(&mut e, "blocked", NOW + HOLD_MS);
    check(
        "hold-clock-back-ends",
        written.get("held_ms").is_none()
            && e.state.reservations == 3
            && e.section("sessions").sent_at == NOW + HOLD_MS
            && e.items()[0]["status"] == "blocked",
    );
    check(
        "hold-window-bounds",
        hold_left(NOW, NOW - HOLD_MS).is_none()
            && hold_left(NOW, NOW - HOLD_MS + 1) == Some(2 * HOLD_MS - 1)
            && hold_left(NOW, NOW) == Some(HOLD_MS)
            && hold_left(NOW, NOW + HOLD_MS).is_none(),
    );

    let mut e = editor();
    let back = NOW - HOUR;
    sync_status(&mut e, "working", NOW);
    let stepped = sync_status(&mut e, "blocked", back);
    check(
        "sent-at-rises-clock-back",
        stepped.get("held_ms").is_none()
            && e.section("sessions").sent_at == NOW + 1
            && e.items()[0]["status"] == "blocked"
            && e.state.reservations == 3,
    );
    check(
        "clock-back-saved-stamps",
        e.state.slots["sessions"].encrypted_ms == back
            && e.state.slots["sessions"].sent_at == NOW + 1,
    );
    let held = sync_status(&mut e, "idle", back + 1000);
    check(
        "hold-after-clock-back",
        held["held_ms"] == 4000 && e.state.reservations == 3,
    );
    sync_status(&mut e, "idle", back + HOLD_MS);
    check(
        "sent-at-rises-again",
        e.section("sessions").sent_at == NOW + 2
            && e.items()[0]["status"] == "idle"
            && e.state.reservations == 4,
    );

    let mut e = editor();
    sync_status(&mut e, "working", NOW);
    let mut saved = state_file(&e.store);
    for name in ["sessions", "machine"] {
        saved["slots"][name]
            .as_object_mut()
            .unwrap()
            .remove("sent_at");
    }
    write_state(&e.store, &saved);
    e.reload();
    sync_status(&mut e, "blocked", back);
    check(
        "sent-at-rises-without-saved-stamp",
        e.state.slots["sessions"].sent_at == NOW + 1 && e.section("sessions").sent_at == NOW + 1,
    );
}

#[test]
fn sync_refreshes_old_envelope() {
    let mut e = editor();
    sync_status(&mut e, "idle", NOW);
    let touched = sync_status(&mut e, "idle", NOW + REFRESH_MS - 1);
    check(
        "touch-before-refresh-age",
        touched["slots"] == "sent"
            && e.fake.slot_puts.len() == 4
            && e.fake.slot_puts[2..] == e.fake.slot_puts[..2]
            && e.state.reservations == 2,
    );

    let mut e = editor();
    sync_status(&mut e, "idle", NOW);
    let old = e.section("sessions");
    let fresh = sync_status(&mut e, "idle", NOW + REFRESH_MS);
    let puts = &e.fake.slot_puts;
    check(
        "refresh-old-envelope",
        fresh["slots"] == "sent"
            && fresh["reservations_left"] == LIMIT - 4
            && e.state.reservations == 4
            && puts.len() == 4
            && (0..2).all(|n| {
                puts[n + 2].0 == puts[n].0
                    && puts[n + 2].1 != puts[n].1
                    && puts[n + 2].2 != puts[n].2
            }),
    );
    check(
        "refresh-new-sent-at",
        e.section("sessions")
            == Section {
                sent_at: NOW + REFRESH_MS,
                ..old
            }
            && e.section("machine").sent_at == NOW + REFRESH_MS,
    );
    check(
        "refresh-reserved-before-put",
        e.fake.reserved_at_slot_put == [1, 2, 3, 4] && e.fake.saved_before_put,
    );
    let after = sync_status(&mut e, "idle", NOW + REFRESH_MS + 1000);
    check(
        "refresh-once",
        after["slots"] == "unchanged" && e.fake.slot_puts.len() == 4 && e.state.reservations == 4,
    );

    let mut e = editor();
    let supplied = json!({"instance":instance(1),"pid":own_pid(),"sessions":[],"sections":{"org.example":{"a":1}}});
    e.sync_with(supplied.clone(), NOW, &no_stat).unwrap();
    let old = e.section("org.example");
    let first = e.state.slots["org.example"].clone();
    let fresh = e.sync_with(supplied, NOW + REFRESH_MS, &no_stat).unwrap();
    let slot = &e.state.slots["org.example"];
    check(
        "refresh-extension-section",
        fresh["slots"] == "sent"
            && e.state.reservations == 6
            && e.fake.slot_puts.len() == 6
            && slot.n == first.n
            && slot.id != first.id
            && slot.envelope != first.envelope
            && slot.written_ms == NOW + REFRESH_MS
            && e.section("org.example")
                == Section {
                    sent_at: NOW + REFRESH_MS,
                    ..old
                },
    );

    let mut e = editor();
    e.fake.slot_status.push_back(Ok(503));
    sync_status(&mut e, "idle", NOW);
    let first = e.state.slots["sessions"].clone();
    let fresh = sync_status(&mut e, "idle", NOW + REFRESH_MS);
    let slot = &e.state.slots["sessions"];
    check(
        "refresh-never-written",
        first.written_ms == 0
            && first.encrypted_ms == NOW
            && fresh["slots"] == "sent"
            && e.state.reservations == 3
            && slot.n == first.n
            && slot.id != first.id
            && slot.written_ms == NOW + REFRESH_MS
            && e.section("sessions").sent_at == NOW + REFRESH_MS,
    );

    let mut e = editor();
    e.fake.slot_status.push_back(Ok(503));
    sync_status(&mut e, "idle", NOW);
    sync_status(&mut e, "idle", NOW + REFRESH_MS - 1);
    check(
        "resend-never-written-before-refresh-age",
        e.fake.slot_puts.len() == 3
            && e.fake.slot_puts[1] == e.fake.slot_puts[0]
            && e.state.reservations == 2,
    );
}

#[test]
fn sync_leave_ignores_hold() {
    let mut e = editor();
    e.sync(&instance(1), &[thread(1)], NOW);
    let first = e.state.slots["sessions"].clone();
    let machine = e.state.slots["machine"].clone();
    let leave = json!({"instance":instance(1),"pid":own_pid(),"sessions":[],"leave":true});
    let at = NOW + 1000;
    let left = e.sync_with(leave, at, &no_stat).unwrap();
    let slot = e.state.slots["sessions"].clone();
    check(
        "leave-inside-hold-writes-sessions",
        left == json!({"status":"ok","slots":"sent","cut":[]})
            && e.section("sessions").body == object(json!({"items":[],"cut":0}))
            && slot.id != first.id
            && slot.envelope != first.envelope
            && slot.encrypted_ms == at
            && slot.written_ms == at
            && e.fake
                .slot_puts
                .contains(&(slot.n, slot.id.clone(), slot.envelope.clone())),
    );
    check(
        "leave-inside-hold-sent-at-rises",
        e.section("sessions").sent_at == at && first.sent_at == NOW,
    );
    check(
        "leave-inside-hold-writes-machine",
        e.section("machine").body
            == object(json!({"host":"testhost","instances":[],"system":{"cores":1},"live":true}))
            && e.state.slots["machine"].id != machine.id
            && e.fake.slot_puts.len() == 4
            && e.state.reservations == 4,
    );
    e.sync(&instance(1), &[thread(1)], at + HOLD_MS);
    let puts = e.fake.slot_puts.len();
    let held = e.sync(&instance(1), &[thread(1), thread(2)], at + HOLD_MS + 1000);
    check(
        "registration-inside-hold-still-waits",
        held["held_ms"] == HOLD_MS - 1000 && e.fake.slot_puts.len() == puts,
    );
}

const CYCLE: u64 = 8 * 1000;

struct Watch {
    temp: Temp,
    fake: Fake,
}

fn watch() -> Watch {
    let temp = Temp::new();
    let store = Store::open(&temp.0).unwrap();
    store.init(pairings().0).unwrap();
    let fake = Fake::new(&store);
    Watch { temp, fake }
}

impl Watch {
    fn state(&self) -> State {
        Store::open(&self.temp.0).unwrap().load().unwrap()
    }

    fn sync(&mut self, input: &Value, now: u64) -> Value {
        let store = Store::open(&self.temp.0).unwrap();
        let mut state = store.load().unwrap();
        let local = Local {
            now_ms: now,
            host: "testhost",
            stat: &no_stat,
            system: json!({"cores":1}),
            lease_ms: None,
        };
        let bytes = serde_json::to_vec(input).unwrap();
        sync(&store, &mut state, &mut self.fake, &bytes, &local).unwrap()
    }

    fn send(&mut self, now: u64) -> Value {
        let store = Store::open(&self.temp.0).unwrap();
        let mut state = store.load().unwrap();
        let note = serde_json::to_vec(&json!([{"type":"note","body":{"text":"x"}}])).unwrap();
        send(&store, &mut state, &mut self.fake, &note, now).unwrap()
    }

    fn cycle(&mut self, input: &Value, now: u64) -> Value {
        let report = self.sync(input, now);
        wait(&self.temp.0, |_| Ok(false)).unwrap();
        report
    }
}

fn written(report: &Value) -> bool {
    (report["slots"] == "sent" || report["slots"] == "unchanged")
        && report.get("slots_error").is_none()
        && report["sections_checked"] == true
}

#[test]
fn failing_slot_write_backs_off_through_waits() {
    let mut w = watch();
    w.fake.slot_answer = 503;
    let input = registration(&instance(1), vec![session(1)]);
    let reports: Vec<Value> = (0..=HOUR / CYCLE)
        .map(|n| w.cycle(&input, NOW + n * CYCLE))
        .collect();
    let state = w.state();
    let count = |status: &str| {
        reports
            .iter()
            .filter(|report| report["slots"] == status)
            .count()
    };
    check(
        "slot-503-hour-makes-8-puts",
        w.fake.slot_puts.len() == 8
            && w.fake
                .slot_puts
                .iter()
                .all(|put| *put == w.fake.slot_puts[0]),
    );
    check(
        "slot-503-hour-failure-count-rises",
        state.slots_failures == 8 && state.slots_retry_ms == NOW + 2_744_000 + SLOT_RETRY_MAX_MS,
    );
    check(
        "slot-503-hour-constant-section-one-reservation",
        state.reservations == 1,
    );
    check(
        "slot-503-hour-reports",
        count("failed") == 8
            && count("retrying") == reports.len() - 8
            && reports
                .iter()
                .all(|report| report["sections_checked"] == false),
    );
    check(
        "slot-503-hour-starts-no-queue-backoff",
        state.queue_retry_ms == 0,
    );
}

#[test]
fn failing_slot_write_spends_bounded_reservations() {
    let mut w = watch();
    w.fake.slot_answer = 503;
    let step = 6 * 1000;
    for n in 0..=HOUR / step {
        let now = NOW + n * step;
        let input = json!({"instance":instance(1),"pid":own_pid(),"sessions":[{"thread":thread(1),"title":"title","status":"working","as_of":now}]});
        w.cycle(&input, now);
    }
    let state = w.state();
    let ids: HashSet<&String> = w.fake.slot_puts.iter().map(|put| &put.1).collect();
    check(
        "slot-503-hour-changing-section-spends-8-reservations",
        state.reservations == 8
            && w.fake.slot_puts.len() == 8
            && ids.len() == 8
            && w.fake.reserved_at_slot_put == [1, 2, 3, 4, 5, 6, 7, 8],
    );
}

#[test]
fn unanswered_queue_post_backs_off_through_waits() {
    let mut w = watch();
    w.fake.put_limit = 0;
    w.fake.put_down = true;
    let queued = w.send(NOW);
    let input = registration(&instance(1), vec![session(1)]);
    let mut posting = Vec::new();
    let mut others = Vec::new();
    let step = 2 * 1000;
    for n in 0..=HOUR / step {
        let (puts, slot_puts) = (w.fake.puts.len(), w.fake.slot_puts.len());
        let report = w.cycle(&input, NOW + n * step);
        if w.fake.puts.len() > puts {
            posting.push((report, w.fake.slot_puts.len() - slot_puts));
        } else {
            others.push(report);
        }
    }
    let state = w.state();
    let machine = w.fake.slot_puts.iter().filter(|put| put.0 == 1).count();
    check(
        "queue-timeout-hour-makes-601-posts",
        queued["status"] == "queued"
            && w.fake.puts.len() == 601
            && w.fake.puts.iter().all(|put| *put == w.fake.puts[0]),
    );
    check(
        "queue-timeout-hour-next-attempt-5-seconds-later",
        state.queue_retry_ms == NOW + HOUR + QUEUE_RETRY_MS && state.pending.len() == 1,
    );
    check(
        "queue-timeout-call-skips-slot-work",
        posting.len() == 600
            && posting.iter().all(|(report, slot_puts)| {
                *slot_puts == 0
                    && report["slots"] == "failed"
                    && report["slots_error"] == "pending submission failed: test send failure"
                    && report["sections_checked"] == false
            }),
    );
    check(
        "queue-timeout-starts-no-slot-backoff",
        state.slots_failures == 0 && state.slots_retry_ms == 0,
    );
    check(
        "queue-timeout-other-calls-write-slots",
        others.iter().all(written)
            && others.len() == 1201
            && machine == 60
            && state.slots["sessions"].written_ms == NOW + 1_802_000
            && state.reservations == 3,
    );
}

#[test]
fn full_mailbox_backs_off_under_status_events() {
    let mut w = watch();
    w.fake.put_limit = 0;
    w.send(NOW);
    let mut reports = Vec::new();
    let mut receipts = Vec::new();
    let mut posts_by_send = 0;
    for second in 0..=HOUR / 1000 {
        let now = NOW + second * 1000;
        let status = if second / 20 % 2 == 0 {
            "working"
        } else {
            "blocked"
        };
        reports.push(w.cycle(&status_input(status), now));
        if second % 600 == 300 {
            let puts = w.fake.puts.len();
            receipts.push(w.send(now));
            posts_by_send += w.fake.puts.len() - puts;
        }
    }
    let state = w.state();
    check(
        "full-mailbox-hour-makes-721-posts",
        w.fake.puts.len() == 721 && state.queue_retry_ms == NOW + HOUR + QUEUE_RETRY_MS,
    );
    check(
        "full-mailbox-hour-posts-head-only",
        w.fake.puts.iter().all(|put| *put == w.fake.puts[0]) && state.pending.len() == 7,
    );
    check(
        "full-mailbox-send-in-backoff-makes-no-post",
        posts_by_send == 0
            && receipts.len() == 6
            && receipts
                .iter()
                .all(|receipt| receipt["status"] == "queued" && receipt["error"] == BACKOFF_QUEUED),
    );
    check(
        "full-mailbox-hour-slot-writes-continue",
        reports.iter().all(written)
            && state.slots_failures == 0
            && state.slots_retry_ms == 0
            && w.fake.slot_puts.iter().filter(|put| put.0 == 0).count() == 181
            && state.slots["machine"].written_ms == NOW + HOUR,
    );
    let puts = w.fake.puts.len();
    let chain: Vec<Value> = (0..16)
        .map(|_| w.sync(&status_input("working"), state.queue_retry_ms))
        .collect();
    check(
        "full-mailbox-sync-chain-makes-one-post",
        w.fake.puts.len() == puts + 1 && chain.iter().all(|report| report["pending"] == 7),
    );
}

#[test]
fn queue_backoff_follows_post_results() {
    let mut e = editor();
    let note = json!([{"type":"note","body":{"text":"x"}}]);
    e.sync(&instance(1), &[], NOW);
    e.fake.put_limit = 0;
    let full = e.send(note.clone(), NOW + 1).unwrap();
    let first_retry = NOW + 1 + QUEUE_RETRY_MS;
    check(
        "queue-status-failure-starts-backoff",
        full["status"] == "queued"
            && full["error"] == "relay send returned 429; saved for retry"
            && e.fake.puts.len() == 1
            && e.state.queue_retry_ms == first_retry,
    );
    let waiting = e.sync(&instance(1), &[], first_retry - 1);
    check(
        "sync-pending-skipped-in-queue-backoff",
        waiting["pending"] == 1 && waiting["slots"] == "unchanged" && e.fake.puts.len() == 1,
    );
    let queued = e.send(note.clone(), first_retry - 1).unwrap();
    check(
        "send-queues-during-queue-backoff",
        queued["status"] == "queued"
            && queued["pending"] == 2
            && queued["error"]
                == "queue backoff is active; retry submits the pending list now, and send or sync submits it after the backoff"
            && e.state.pending.len() == 2
            && e.fake.puts.len() == 1
            && e.state.queue_retry_ms == first_retry,
    );
    let mut at = first_retry;
    let mut constant = true;
    for attempt in 2..=12 {
        let report = e.sync(&instance(1), &[], at);
        constant &= report["pending"] == 2
            && e.fake.puts.len() == attempt
            && e.state.queue_retry_ms == at + QUEUE_RETRY_MS;
        at += QUEUE_RETRY_MS;
    }
    check(
        "queue-backoff-stays-5-seconds",
        constant && QUEUE_RETRY_MS == 5000,
    );
    e.state.queue_retry_ms = at + QUEUE_RETRY_MS + 1;
    e.save();
    e.fake.put_limit = 13;
    let partial = e.sync(&instance(1), &[], at);
    check(
        "queue-retry-ahead-expired",
        partial["pending"] == 1 && e.fake.puts.len() == 14 && e.fake.accepted.len() == 1,
    );
    check(
        "queue-failure-after-success-starts-backoff",
        e.state.queue_retry_ms == at + QUEUE_RETRY_MS,
    );
    e.fake.put_limit = usize::MAX;
    let resumed = e.sync(&instance(1), &[], at + QUEUE_RETRY_MS);
    check(
        "sync-pending-resumes",
        resumed["pending"] == 0 && e.fake.accepted.len() == 2 && e.state.pending.is_empty(),
    );
    let saved = state_file(&e.store);
    check(
        "queue-success-clears-backoff",
        e.state.queue_retry_ms == 0
            && saved.get("queue_retry_ms").is_none()
            && saved.get("queue_failures").is_none(),
    );

    let later = NOW + 2 * HOUR;
    e.fake.put_limit = e.fake.puts.len();
    e.fake.put_down = true;
    let down = e.send(note.clone(), later).unwrap();
    check(
        "send-transport-failure-starts-queue-backoff",
        down["status"] == "queued"
            && down["pending"] == 1
            && down["error"] == "test send failure"
            && e.state.queue_retry_ms == later + QUEUE_RETRY_MS,
    );
    let down = || {
        Ok(Fake {
            put_limit: 0,
            put_down: true,
            ..Fake::new(&e.store)
        })
    };
    let retried = retry(&e.store, &mut e.state, down, later + 3);
    e.reload();
    check(
        "retry-transport-failure-restarts-queue-backoff",
        refusal(retried) == Some((1, "test send failure".into()))
            && e.state.pending.len() == 1
            && e.state.queue_retry_ms == later + 3 + QUEUE_RETRY_MS,
    );
    let full = || {
        Ok(Fake {
            put_limit: 0,
            ..Fake::new(&e.store)
        })
    };
    let retried = retry(&e.store, &mut e.state, full, later + 4);
    e.reload();
    check(
        "retry-status-failure-restarts-queue-backoff",
        refusal(retried) == Some((1, "relay send returned 429; saved for retry".into()))
            && e.state.pending.len() == 1
            && e.state.queue_retry_ms == later + 4 + QUEUE_RETRY_MS,
    );
    let retried = retry(
        &e.store,
        &mut e.state,
        || Ok(Fake::new(&e.store)),
        later + 5,
    );
    e.reload();
    check(
        "retry-submits-during-queue-backoff",
        retried.is_ok_and(|report| report == json!({"status":"sent","pending":0}))
            && e.state.pending.is_empty(),
    );
    check(
        "retry-success-clears-queue-backoff",
        e.state.queue_retry_ms == 0,
    );

    let end = later + HOUR;
    e.fake.put_down = false;
    e.fake.put_limit = e.fake.puts.len();
    e.send(note.clone(), end).unwrap();
    e.fake.put_down = true;
    let failed = e.sync(&instance(1), &[thread(2)], end + QUEUE_RETRY_MS);
    check(
        "sync-pending-failure-reported",
        failed["status"] == "ok"
            && failed["slots"] == "failed"
            && failed["slots_error"] == "pending submission failed: test send failure"
            && failed["pending"] == 1
            && e.state.queue_retry_ms == end + 2 * QUEUE_RETRY_MS,
    );
    e.fake.put_limit = usize::MAX;
    let sent = e.send(note.clone(), end + 2 * QUEUE_RETRY_MS).unwrap();
    check(
        "send-success-clears-queue-backoff",
        sent["status"] == "sent" && e.state.pending.is_empty() && e.state.queue_retry_ms == 0,
    );

    let mut e = editor();
    e.fake.slot_status.push_back(Ok(404));
    e.sync(&instance(1), &[], NOW);
    e.fake.put_limit = 0;
    e.send(note, NOW + 1).unwrap();
    e.fake.put_limit = usize::MAX;
    let submitted = e.sync(&instance(1), &[], NOW + UNSUPPORTED_MS - 1);
    check(
        "sync-pending-submits-while-unsupported",
        submitted["pending"] == 0
            && submitted["slots"] == "unsupported"
            && e.fake.accepted.len() == 1,
    );
}

#[test]
fn queue_and_slot_backoffs_are_independent() {
    let mut e = editor();
    let note = json!([{"type":"note","body":{"text":"x"}}]);
    let queue = |e: &Side| e.state.queue_retry_ms;
    let slots = |e: &Side| (e.state.slots_failures, e.state.slots_retry_ms);
    let one = [thread(1)];
    let two = [thread(1), thread(2)];
    let three = [thread(1), thread(2), thread(3)];
    let slot_retry = NOW + SLOT_RETRY_FIRST_MS;
    e.fake.slot_answer = 503;
    let failed = e.sync(&instance(1), &one, NOW);
    check(
        "slot-failure-starts-no-queue-backoff",
        failed["slots"] == "failed" && slots(&e) == (1, slot_retry) && queue(&e) == 0,
    );
    let sent = e.send(note.clone(), NOW + 1).unwrap();
    check(
        "send-submits-during-slot-backoff",
        sent["status"] == "sent" && e.fake.accepted.len() == 1 && slots(&e) == (1, slot_retry),
    );
    e.fake.put_limit = e.fake.puts.len();
    e.send(note.clone(), NOW + 2).unwrap();
    check(
        "queue-failure-keeps-slot-backoff",
        queue(&e) == NOW + 2 + QUEUE_RETRY_MS && slots(&e) == (1, slot_retry),
    );
    e.fake.put_limit = usize::MAX;
    let submitted = e.sync(&instance(1), &one, NOW + 2 + QUEUE_RETRY_MS);
    check(
        "sync-submits-pending-during-slot-backoff",
        submitted["pending"] == 0
            && submitted["slots"] == "retrying"
            && e.fake.accepted.len() == 2
            && e.fake.slot_puts.len() == 1,
    );
    check(
        "queue-success-keeps-slot-backoff",
        queue(&e) == 0 && slots(&e) == (1, slot_retry),
    );
    e.fake.put_limit = e.fake.puts.len();
    let full_at = slot_retry - 1;
    e.send(note.clone(), full_at).unwrap();
    e.fake.slot_answer = 204;
    let recovered = e.sync(&instance(1), &one, slot_retry);
    check(
        "slot-success-keeps-queue-backoff",
        recovered["slots"] == "sent"
            && recovered["pending"] == 1
            && e.fake.slot_puts.len() == 3
            && slots(&e) == (0, 0)
            && queue(&e) == full_at + QUEUE_RETRY_MS,
    );
    let post_at = slot_retry + HOLD_MS;
    let full = e.sync(&instance(1), &two, post_at);
    check(
        "answered-queue-failure-keeps-slot-work",
        full["pending"] == 1
            && written(&full)
            && full["slots"] == "sent"
            && e.fake.order.ends_with(&["put", "slot", "slot"])
            && queue(&e) == post_at + QUEUE_RETRY_MS
            && slots(&e) == (0, 0),
    );
    e.fake.put_down = true;
    let down_at = post_at + QUEUE_RETRY_MS;
    let (slot_puts, reserved) = (e.fake.slot_puts.len(), e.state.reservations);
    let down = e.sync(&instance(1), &three, down_at);
    check(
        "unanswered-post-skips-slot-work",
        down["slots"] == "failed"
            && down["slots_error"] == "pending submission failed: test send failure"
            && e.fake.slot_puts.len() == slot_puts
            && e.state.reservations == reserved
            && e.fake.order.last() == Some(&"put"),
    );
    check(
        "unanswered-post-starts-no-slot-backoff",
        slots(&e) == (0, 0) && queue(&e) == down_at + QUEUE_RETRY_MS,
    );
    let puts = e.fake.puts.len();
    let next = e.sync(&instance(1), &three, down_at + 1);
    check(
        "slot-work-resumes-in-next-call",
        next["slots"] == "sent"
            && next["pending"] == 1
            && e.fake.puts.len() == puts
            && e.fake.slot_puts.len() == slot_puts + 2
            && e.items().len() == 3,
    );
}

#[test]
fn leave_writes_during_slot_backoff() {
    let mut e = editor();
    let slots = |e: &Side| (e.state.slots_failures, e.state.slots_retry_ms);
    let leave = json!({"instance":instance(1),"pid":own_pid(),"sessions":[],"leave":true});
    let two = [thread(1), thread(2)];
    e.sync(&instance(1), &[thread(1)], NOW);
    e.fake.slot_answer = 503;
    let failed_at = NOW + HOLD_MS;
    e.sync(&instance(1), &two, failed_at);
    let waiting = e.sync(&instance(1), &two, failed_at + 1);
    check(
        "sync-makes-no-put-during-slot-backoff",
        waiting["slots"] == "retrying"
            && e.fake.slot_puts.len() == 3
            && slots(&e) == (1, failed_at + SLOT_RETRY_FIRST_MS),
    );
    let left = e.sync_with(leave.clone(), failed_at + 2, &no_stat).unwrap();
    check(
        "leave-makes-one-put-during-slot-backoff",
        left == json!({"status":"ok","slots":"failed","slots_error":"relay slot write returned 503","cut":[]})
            && e.fake.slot_puts.len() == 4
            && e.state.instances.is_empty()
            && slots(&e) == (2, failed_at + 2 + 2 * SLOT_RETRY_FIRST_MS),
    );
    e.sync(&instance(1), &[thread(1)], failed_at + 3);
    e.fake.slot_answer = 204;
    let left = e.sync_with(leave, failed_at + 4, &no_stat).unwrap();
    check(
        "leave-during-slot-backoff-empties-relay-sections",
        left == json!({"status":"ok","slots":"sent","cut":[]})
            && e.section("sessions").body == object(json!({"items":[],"cut":0}))
            && e.section("machine").body
                == object(
                    json!({"host":"testhost","instances":[],"system":{"cores":1},"live":true}),
                )
            && e.fake.slot_puts.len() == 6
            && slots(&e) == (0, 0),
    );
}

#[test]
fn loads_shared_backoff_members_as_slot_backoff() {
    let mut e = editor();
    e.fake.put_limit = 0;
    e.send(json!([{"type":"note","body":{"text":"x"}}]), NOW)
        .unwrap();
    let mut saved = state_file(&e.store);
    let members = saved.as_object_mut().unwrap();
    members.remove("queue_retry_ms");
    members.insert("slots_failures".into(), 3.into());
    members.insert("slots_retry_ms".into(), (NOW + 60_000).into());
    write_state(&e.store, &saved);
    e.reload();
    check(
        "old-backoff-members-load-as-slot-backoff",
        (e.state.slots_failures, e.state.slots_retry_ms) == (3, NOW + 60_000)
            && e.state.queue_retry_ms == 0
            && e.state.pending.len() == 1,
    );
    e.fake.put_limit = usize::MAX;
    let report = e.sync(&instance(1), &[thread(1)], NOW + 1);
    check(
        "old-backoff-members-stop-slot-writes-only",
        report["pending"] == 0
            && report["slots"] == "retrying"
            && e.fake.accepted.len() == 1
            && e.fake.slot_puts.is_empty(),
    );
}

#[test]
fn sync_reports_whether_sections_were_checked() {
    let mut e = editor();
    let names: Object = (0..14)
        .map(|n| (format!("m{n:02}"), json!({"v":n})))
        .collect();
    let late = |sessions: Value| json!({"instance":instance(3),"pid":own_pid(),"sessions":sessions,"sections":{"z-late":{}}});
    let slot_error = json!([{"name":"z-late","error":"all 16 slots hold other sections"}]);
    e.sync_with(
        json!({"instance":instance(2),"pid":own_pid(),"sessions":[],"sections":names}),
        NOW,
        &no_stat,
    )
    .unwrap();
    let full = e
        .sync_with(late(json!([])), NOW + HOLD_MS, &no_stat)
        .unwrap();
    check(
        "sections-checked-after-full-pass",
        full["slots"] == "sent"
            && full["sections_checked"] == true
            && full["section_errors"] == slot_error,
    );
    let held = e
        .sync_with(late(json!([session(1)])), NOW + HOLD_MS + 1000, &no_stat)
        .unwrap();
    check(
        "sections-checked-while-held",
        held["held_ms"] == HOLD_MS - 1000
            && held["sections_checked"] == true
            && held["section_errors"] == slot_error,
    );
    e.fake.slot_status.push_back(Ok(503));
    let failed_at = NOW + 2 * HOLD_MS;
    let failed = e
        .sync_with(late(json!([session(1)])), failed_at, &no_stat)
        .unwrap();
    check(
        "sections-unchecked-after-failed-write",
        failed["slots"] == "failed"
            && failed["sections_checked"] == false
            && failed["section_errors"] == json!([]),
    );
    let retrying = e
        .sync_with(late(json!([session(1)])), failed_at + 1, &no_stat)
        .unwrap();
    check(
        "sections-unchecked-while-retrying",
        retrying["slots"] == "retrying"
            && retrying["sections_checked"] == false
            && retrying["section_errors"] == json!([]),
    );
    e.fake.slot_status.push_back(Ok(404));
    let ended = e
        .sync_with(
            late(json!([session(1)])),
            failed_at + SLOT_RETRY_FIRST_MS,
            &no_stat,
        )
        .unwrap();
    let skipped = e
        .sync_with(
            late(json!([session(1), session(2)])),
            failed_at + SLOT_RETRY_FIRST_MS + 1,
            &no_stat,
        )
        .unwrap();
    check(
        "sections-unchecked-while-unsupported",
        ended["slots"] == "unsupported"
            && ended["sections_checked"] == false
            && skipped["slots"] == "unsupported"
            && skipped["sections_checked"] == false,
    );

    let mut e = editor();
    e.state.reservations = LIMIT;
    e.save();
    let exhausted = e.sync(&instance(1), &[thread(1)], NOW);
    check(
        "sections-checked-when-reservations-exhausted",
        exhausted["slots"] == "failed" && exhausted["sections_checked"] == true,
    );
}

#[test]
fn receive_and_wait_keep_backoffs() {
    let mut e = editor();
    let backoffs = |state: &State| {
        (
            state.slots_failures,
            state.slots_retry_ms,
            state.queue_retry_ms,
        )
    };
    let started = (1, NOW + SLOT_RETRY_FIRST_MS, NOW + 1 + QUEUE_RETRY_MS);
    e.fake.slot_status.push_back(Ok(503));
    e.sync(&instance(1), &[thread(1)], NOW);
    e.fake.put_limit = 0;
    e.send(json!([{"type":"note","body":{"text":"x"}}]), NOW + 1)
        .unwrap();
    let path = e.store.dir.join("state.json");
    let file = || (fs::metadata(&path).unwrap().ino(), fs::read(&path).unwrap());
    let before = file();
    e.receive();
    check(
        "receive-empty-queue-keeps-state-file",
        backoffs(&e.state) == started && file() == before,
    );
    e.push(1, NOW, &[send_record(1, 1, "one")]);
    e.receive();
    check(
        "receive-batch-keeps-backoffs",
        backoffs(&e.state) == started && e.inbox_ids() == [rid(1)],
    );
    let Side { temp, store, .. } = e;
    drop(store);
    let before = file();
    let failed = wait(&temp.0, |_| Err("down".into()));
    check(
        "wait-failure-keeps-state-file",
        failed.is_err_and(|error| error.to_string() == "down") && file() == before,
    );
    let ready = wait(&temp.0, |pairing| Ok(pairing.role == "editor")).unwrap();
    let empty = wait(&temp.0, |_| Ok(false)).unwrap();
    check(
        "wait-answer-keeps-state-file",
        ready == json!({"status":"ready"})
            && empty == json!({"status":"empty"})
            && file() == before,
    );
    let during = wait(&temp.0, |_| {
        let store = Store::open(&temp.0)?;
        let mut state = store.load()?;
        state.reservations += 1;
        store.save(&state)?;
        Ok(true)
    });
    let state = Store::open(&temp.0).unwrap().load().unwrap();
    check(
        "wait-holds-no-lock-during-request",
        during.is_ok() && state.reservations == 3 && backoffs(&state) == started,
    );
}

fn reversed() -> Vec<(&'static str, &'static str)> {
    REVERSED
        .iter()
        .flat_map(|(test, names)| names.iter().map(move |name| (*test, *name)))
        .collect()
}

#[test]
fn every_check_is_reversed() {
    let sources = [
        include_str!("cli_tests.rs"),
        include_str!("cli_tests/live_tests.rs"),
    ]
    .concat();
    let mut found: Vec<String> = sources
        .split("check(")
        .skip(1)
        .filter_map(|rest| {
            let rest = rest.trim_start().strip_prefix('"')?;
            let name = &rest[..rest.find('"')?];
            let plain = name
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
            (plain && !name.is_empty()).then(|| name.to_owned())
        })
        .collect();
    let mut listed: Vec<String> = reversed()
        .into_iter()
        .map(|(_, name)| name.to_owned())
        .collect();
    found.sort();
    listed.sort();
    let mut distinct = found.clone();
    distinct.dedup();
    assert_eq!(distinct, found, "a check name appears twice");
    assert_eq!(found, listed, "the reversed list must name every check");
}

#[test]
fn counterfactuals() {
    if env::var_os("STRAPS_CLI_INVERT").is_some() {
        return;
    }
    let pairs = reversed();
    let workers = std::thread::available_parallelism()
        .map_or(1, usize::from)
        .min(4);
    let run_reversed = |(test, name): &(&str, &str)| {
        let output = Command::new(env::current_exe().unwrap())
            .args(["--exact", &format!("cli_tests::{test}"), "--nocapture"])
            .env("STRAPS_CLI_INVERT", name)
            .stdin(Stdio::null())
            .output()
            .unwrap();
        if output.status.success() {
            return Some(format!("counterfactual did not fail: {name}"));
        }
        (!String::from_utf8_lossy(&output.stderr).contains(name))
            .then(|| format!("wrong counterfactual failed: {name}"))
    };
    let failures: Vec<String> = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..workers)
            .map(|worker| {
                let pairs = &pairs;
                scope.spawn(move || {
                    pairs
                        .iter()
                        .skip(worker)
                        .step_by(workers)
                        .filter_map(run_reversed)
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        handles
            .into_iter()
            .flat_map(|handle| handle.join().unwrap())
            .collect()
    });
    assert!(failures.is_empty(), "{failures:?}");
}

#[test]
fn parses_decimal_offsets() {
    check(
        "offset-decimal",
        inbox_offset("016").is_ok_and(|value| value == 16),
    );
    check(
        "offset-nondigits",
        ["", "+1", "-1", " 1", "1 ", "1.0", "١"]
            .into_iter()
            .all(|value| inbox_offset(value).is_err()),
    );
    check(
        "offset-overflow",
        inbox_offset(&format!("{}0", usize::MAX)).is_err(),
    );
}
#[test]
fn maps_wait_statuses() {
    check("wait-ready", wait_status(200).is_ok_and(|ready| ready));
    check("wait-empty", wait_status(204).is_ok_and(|ready| !ready));
    check(
        "wait-errors",
        [503, 400].into_iter().all(|status| {
            wait_status(status)
                .is_err_and(|error| error.to_string() == format!("relay wait returned {status}"))
        }),
    );
}

#[test]
fn parses_process_start_time() {
    check(
        "start-plain",
        start_time("12 (nvim) S 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 999 20") == Some(999),
    );
    check(
        "start-spaces-parens",
        start_time("12 (a) b) c) S 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 4242 20")
            == Some(4242),
    );
    check("start-short", start_time("12 (nvim) S 1 2").is_none());
    check("start-no-paren", start_time("12 nvim S").is_none());
}

#[test]
fn private_state_refusal() {
    let temp = Temp::new();
    let store = Store::open(&temp.0).unwrap();
    let other = Temp::new();
    fs::write(&other.0, b"secret").unwrap();
    std::os::unix::fs::symlink(&other.0, temp.0.join("state.json")).unwrap();
    assert!(store.load().is_err());
    assert!(store.init(pairings().0).is_err());
    fs::remove_file(temp.0.join("state.json")).unwrap();
    store.init(pairings().0).unwrap();
    fs::set_permissions(
        temp.0.join("state.json"),
        std::os::unix::fs::PermissionsExt::from_mode(0o644),
    )
    .unwrap();
    assert!(store.load().is_err());
    fs::remove_file(&other.0).unwrap();
}

#[test]
fn pair_command_refusals() {
    let temp = Temp::new();
    let state = temp.0.to_string_lossy().into_owned();
    let args =
        |origin: &str, label: &str| ["--state", &state, "pair", origin, label].map(String::from);
    let began = std::time::Instant::now();
    let unreachable = run(&args("https://127.0.0.1:1", "laptop"));
    check(
        "pair-unreachable-error",
        unreachable.is_err() && began.elapsed() < Duration::from_secs(5),
    );
    check(
        "pair-unreachable-no-state",
        !temp.0.join("state.json").exists() && temp.0.join("lock").exists(),
    );
    check(
        "pair-http-origin",
        run(&args("http://relay.example", "laptop"))
            .is_err_and(|e| e.to_string().contains("HTTPS")),
    );
    check(
        "pair-control-label",
        run(&args("https://relay.example", "a\u{7}b"))
            .is_err_and(|e| e.to_string().contains("label")),
    );
    check(
        "pair-format-label",
        run(&args("https://relay.example", "work\u{ad}laptop"))
            .is_err_and(|e| e.to_string().contains("label")),
    );
    check(
        "pair-long-label",
        run(&args("https://relay.example", &"x".repeat(65)))
            .is_err_and(|e| e.to_string().contains("label")),
    );
    Store::open(&temp.0).unwrap().init(pairings().0).unwrap();
    check(
        "pair-existing-state",
        run(&args("https://127.0.0.1:1", "laptop"))
            .is_err_and(|e| e.to_string().contains("refusing overwrite")),
    );
}

#[test]
fn provision_reports_approval_check() {
    let value = provision("https://example.com", "127.0.0.1:8080").unwrap();
    let routes: Vec<straps_message_client::document::Route> =
        serde_json::from_value(value["relay"]["routes"].clone()).unwrap();
    check(
        "provision-check",
        value["check"] == approval_check(&routes).unwrap(),
    );
    check(
        "provision-check-shape",
        value["check"]
            .as_str()
            .is_some_and(|c| c.len() == 14 && c.as_bytes()[4] == b'-' && c.as_bytes()[9] == b'-'),
    );
}

fn pair_over_memory(
    temp: &Temp,
    faults: &[straps_message_client::test_support::Fault],
    commit_margin: Duration,
) -> (
    Result<serde_json::Value>,
    EditorSecrets,
    straps_message_client::test_support::MemoryRelay,
) {
    use straps_message_client::{
        pairing::{AppRun, AppSecrets, app_session, derive},
        test_support::{MemoryRelay, Tap},
    };
    let relay = MemoryRelay::default();
    for fault in faults {
        relay.fault(*fault);
    }
    let secrets = EditorSecrets::random().unwrap();
    let kept = EditorSecrets {
        code: secrets.code,
        kem_seed: secrets.kem_seed,
        exchange: secrets.exchange,
        nonce: secrets.nonce,
    };
    let slot = derive(&secrets.code, "https://relay.example").unwrap().slot;
    let (editor_in, to_editor) = std::io::pipe().unwrap();
    let (app_in, to_app) = std::io::pipe().unwrap();
    let timing = Timing {
        lifetime: Duration::from_secs(5),
        poll: Duration::from_millis(10),
        retry_pause: Duration::from_millis(10),
        commit_margin,
    };
    let app = {
        let relay = relay.clone();
        let code = secrets.code;
        std::thread::spawn(move || {
            let began = std::time::Instant::now();
            while relay.stored(&slot, 1).is_none() {
                if began.elapsed() > Duration::from_secs(5) {
                    drop(to_editor);
                    return;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            let mut output = Tap::new("Type this number on the machine: ", Some(to_editor), |n| n);
            let _ = app_session(AppRun {
                transport: &mut relay.handle(),
                origin: "https://relay.example",
                code,
                secrets: AppSecrets::random().unwrap(),
                timing,
                modulus: SAS_MODULUS,
                output: &mut output,
                input: &mut std::io::BufReader::new(app_in),
            });
        })
    };
    let store = Store::open(&temp.0).unwrap();
    let mut output = Tap::new("Type this number on the phone: ", Some(to_app), |n| n);
    let result = pair(
        &store,
        "https://relay.example",
        "laptop",
        &mut relay.handle(),
        secrets,
        timing,
        Terminal {
            output: &mut output,
            input: &mut std::io::BufReader::new(editor_in),
        },
    );
    drop(output);
    app.join().unwrap();
    (result, kept, relay)
}

#[test]
fn pair_command_writes_only_editor_state() {
    let temp = Temp::new();
    let (result, secrets, _) = pair_over_memory(&temp, &[], Duration::from_secs(1));
    let value = result.unwrap();
    let mut names: Vec<_> = fs::read_dir(&temp.0)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    let state_bytes = fs::read(temp.0.join("state.json")).unwrap();
    let state_text = String::from_utf8(state_bytes).unwrap();
    let state: serde_json::Value = serde_json::from_str(&state_text).unwrap();
    check("pair-files", names == ["lock", "state.json"]);
    check(
        "pair-editor-role",
        state["pairing"]["role"] == "editor" && state["pairing"]["pair"] == value["pair"],
    );
    check(
        "pair-status",
        value["status"] == "initialized" && value["label"] == "laptop",
    );
    check(
        "pair-state-keys",
        state.as_object().unwrap().keys().all(|k| {
            matches!(
                k.as_str(),
                "version" | "pairing" | "reservations" | "pending" | "inbox"
            )
        }),
    );
    let secret_texts = [
        hex(&secrets.code),
        hex(&secrets.kem_seed),
        hex(&secrets.exchange),
        hex(&secrets.nonce),
    ];
    check(
        "pair-no-ephemeral",
        secret_texts
            .iter()
            .all(|s| !state_text.contains(s.as_str()))
            && !state_text.contains(&straps_message_client::pairing::encode_code(&secrets.code)),
    );
    check(
        "pair-loads",
        Store::open(&temp.0)
            .unwrap()
            .load()
            .is_ok_and(|s| s.pairing.role == "editor"),
    );
}

#[test]
fn pair_command_late_number_leaves_no_state() {
    let temp = Temp::new();
    let (result, _, relay) = pair_over_memory(&temp, &[], Duration::from_secs(10));
    check(
        "late-number-error",
        result.is_err_and(|e| e.to_string().contains("too little session time")),
    );
    check(
        "late-number-no-state",
        !temp.0.join("state.json").exists() && relay.puts().iter().all(|(i, _)| *i != 5),
    );
}

#[test]
fn pair_command_lost_final_message_removes_state() {
    let temp = Temp::new();
    let (result, _, _) = pair_over_memory(
        &temp,
        &[straps_message_client::test_support::Fault::Status {
            index: 5,
            status: 502,
            store: false,
            times: 3,
        }],
        Duration::from_secs(1),
    );
    check(
        "lost-final-error",
        result.is_err_and(|e| e.to_string().contains("nothing was saved")),
    );
    check(
        "lost-final-no-state",
        !temp.0.join("state.json").exists() && temp.0.join("lock").exists(),
    );
}

const REVERSED: &[(&str, &[&str])] = &[
    (
        "lifecycle",
        &[
            "no-overwrite",
            "directory-private",
            "file-private",
            "state-version",
            "state-initial-members",
            "send-queued-status",
            "reservation-durable",
            "pending-durable",
            "envelope-saved-before-put",
            "retry-failure",
            "exact-retry",
            "pending-removed",
            "chunk-shape",
            "chunk-record",
            "send-sent-status",
            "reservation-limit",
            "encode-failure",
            "consumed-before-encrypt",
            "https-origin",
            "canonical-origin",
            "provision-digest",
            "provision-independent",
            "removed-commands",
        ],
    ),
    (
        "send_input_rules",
        &[
            "send-fills-id-at",
            "send-random-ids",
            "send-keeps-id-at",
            "send-empty-array",
            "send-sixty-four",
            "send-sixty-five",
            "send-not-array",
            "send-unknown-member",
            "send-null-id",
            "send-bad-id",
            "send-repeat-id",
            "send-missing-body",
            "send-body-array",
            "send-session-needs-thread",
            "send-known-body-rule",
            "send-strict-rule",
            "send-at-range",
            "editor-sends-app-bound-types",
            "app-sends-editor-bound-types",
            "editor-refuses-editor-bound-types",
            "app-refuses-app-bound-types",
            "refusal-names-type",
            "unknown-type-both-roles",
        ],
    ),
    (
        "send_packs_in_order",
        &[
            "send-multi-record-chunk",
            "send-split-stream",
            "send-split-seq",
            "send-split-reassembles",
            "send-split-fills-parts",
            "pending-queued",
            "pending-order",
            "submit-head-only",
            "submit-stops-at-first-failure",
            "accepted-in-seq-order",
            "send-bound-all-or-nothing",
            "app-refuses-two-chunks",
            "app-sends-one-chunk",
        ],
    ),
    (
        "parses_batch_frames",
        &[
            "frames-two",
            "frames-empty",
            "frames-empty-envelope",
            "frames-truncated-header",
            "frames-truncated-body",
            "frames-trailing-byte",
            "frames-bad-id",
            "frames-bad-ack",
            "frames-thirty-two",
            "frames-thirty-three",
        ],
    ),
    (
        "receive_batches",
        &[
            "ack-failure",
            "saved-before-ack-error",
            "ack-last-token",
            "redelivered-uncounted",
            "redelivered-batch-new-chunk",
            "receive-page-newest-first",
            "batch-ids-replaced",
            "stale-seq-counted",
            "stale-after-later-batch",
            "dropped-counted",
            "dropped-does-not-block",
            "dropped-not-stale",
            "dropped-redelivered-uncounted",
            "record-duplicate-id",
            "data-not-array-dropped",
            "receive-keeps-unknown-record",
            "receive-drops-malformed-records",
            "unknown-record-no-delivery",
            "delivery-sent-at",
        ],
    ),
    (
        "receive_reads_eight_batches",
        &[
            "receive-batch-bound",
            "receive-batch-size",
            "receive-page-size",
            "receive-rest",
            "inbox-first-page",
            "inbox-older-page",
            "inbox-past-end",
        ],
    ),
    (
        "receive_streams",
        &[
            "stream-three-parts",
            "partial-saved",
            "stream-reassembled",
            "partial-discarded-by-other-stream",
            "discarded-stream-uncounted",
            "partial-out-of-order",
            "partial-restart",
            "stream-total-mismatch",
            "stream-single-batch",
        ],
    ),
    (
        "app_role_receives",
        &[
            "app-stores-seq",
            "app-stores-records",
            "app-no-deliveries",
            "section-in-queue-dropped",
            "app-counts-stale",
            "app-sync-refused",
        ],
    ),
    (
        "migrates_v5_editor_state",
        &[
            "migrate-version",
            "migrate-pairing-reservations",
            "migrate-pending-dropped",
            "migrate-roster-dropped",
            "migrate-note-reply",
            "migrate-session-send",
            "migrate-reply-member",
            "migrate-rest-dropped",
            "migrate-deliveries-kept",
            "migrate-counters",
            "migrate-in-place-once",
            "migrate-reply-command",
            "migrate-new-delivered",
            "migrate-editor-send",
        ],
    ),
    (
        "migrates_v5_app_state",
        &[
            "migrate-app-loads",
            "migrate-app-members",
            "migrate-app-inbox",
            "migrate-app-no-deliveries",
            "migrate-app-send",
            "load-version-other",
            "load-version-null",
            "load-incomplete-v5",
        ],
    ),
    (
        "load_checks_state",
        &[
            "load-bounds-accepted",
            "load-unknown-member",
            "load-orphan-delivery",
            "load-delivery-other-type",
            "load-delivery-sent-at",
            "load-seq-bound",
            "load-seq-max",
            "load-reservations-bound",
            "load-batch-bound",
            "load-batch-format",
            "load-partial-accepted",
            "load-partial-total",
            "load-partial-total-above",
            "load-partial-empty",
            "load-partial-complete",
            "load-partial-stream",
            "load-null-partial",
            "load-slot-number",
            "load-slot-duplicate-number",
            "load-slot-id",
            "load-slot-digest",
            "load-slot-name",
            "load-instance-bound",
            "load-instance-bad-id",
            "load-instance-pid-zero",
            "load-instance-duplicate",
            "load-session-bound",
            "load-mirror-sessions",
            "load-session-status",
            "load-session-title",
            "load-session-thread",
            "load-session-repeat-thread",
            "load-session-parent-self",
            "load-session-open",
            "load-instance-cwd",
            "load-instance-section-name",
            "load-null-start",
        ],
    ),
    (
        "sync_writes_sections",
        &[
            "sections-first-write",
            "sessions-section-shape",
            "machine-section-shape",
            "slot-reserved-before-put",
            "sync-output-members",
            "reservations-left",
            "sections-unchanged",
            "sync-no-change-no-write",
            "section-held",
            "hold-last-millisecond",
            "hold-ends",
            "changed-section-content",
            "write-new-identifier",
            "touch-machine-not-due",
            "touch-machine",
            "touch-no-reservation",
            "touch-sessions-not-due",
            "touch-sessions",
            "touch-clock-backwards",
        ],
    ),
    (
        "sync_publishes_extension_sections",
        &[
            "extension-single",
            "extension-section-shape",
            "extension-slot-numbers",
            "canonical-key-order",
            "section-name-reserved",
            "section-name-invalid",
            "sections-not-object",
            "sections-count",
            "section-body-at-limit",
            "seventeenth-name-error",
            "seventeenth-no-reservation",
            "sections-empty-array",
            "slot-map-kept",
            "unsupplied-not-touched",
            "slot-map-expired",
            "slot-number-reused",
        ],
    ),
    (
        "sync_leaves_out_refused_sections",
        &[
            "refused-section-sync-ok",
            "refused-section-not-object-named",
            "refused-section-too-large-named",
            "refused-section-serde-size-named",
            "refused-section-count",
            "refused-section-left-out",
            "refused-section-good-published",
            "refused-section-replaces-stored-body",
            "refused-section-with-slot-error",
            "refused-section-leave-output",
        ],
    ),
    (
        "sync_backs_off_slot_writes",
        &[
            "slot-failed",
            "slot-failed-state",
            "slot-retrying",
            "retry-saved-envelope",
            "slot-transport-error",
            "slot-backoff-doubles",
            "backoff-before-reservation",
            "slot-backoff-cap",
            "slot-retry-at-cap-waits",
            "slot-retry-ahead-expired",
            "slot-recovers",
            "slot-unsupported",
            "slot-unsupported-skip",
            "slot-unsupported-expires",
            "slot-unsupported-recovers",
            "slot-unsupported-ahead-expired",
            "slot-reservations-exhausted",
            "exhausted-machine-touch",
            "exhausted-no-touch-before-due",
            "exhausted-changed-machine-touch-saved",
            "slot-encode-failed",
            "slot-saved-before-error",
        ],
    ),
    (
        "sync_leave_pending_and_counts",
        &[
            "leave-output",
            "leave-sections-empty",
            "leave-unknown-id-ignored",
            "leave-slots-error",
            "sync-submits-pending",
            "sync-pending-before-slots",
            "sync-pending-failure",
            "counter-reset-saved",
            "counter-reset-next-zero",
        ],
    ),
    (
        "sync_leave_ignores_hold",
        &[
            "leave-inside-hold-writes-sessions",
            "leave-inside-hold-sent-at-rises",
            "leave-inside-hold-writes-machine",
            "registration-inside-hold-still-waits",
        ],
    ),
    (
        "sessions_section_fits",
        &[
            "sessions-sorted",
            "title-clean",
            "quoted-titles-fit",
            "long-titles-cut",
            "shorten-keeps-items",
            "shorten-longest",
            "shorten-maximal",
            "shorten-only-longest",
            "shorten-char-boundary",
            "overflow-items-cut",
            "overflow-fits",
            "overflow-output-cut-empty",
            "overflow-thread-still-owned",
        ],
    ),
    (
        "sync_delivers_records",
        &[
            "stored-all-well-formed",
            "delivery-entries",
            "deliver-records",
            "undeliverable-unlisted",
            "deliver-states-saved",
            "deliver-once",
            "route-first-owner",
            "note-reply-not-delivered",
            "waiting-accepted",
            "waiting-bad-id",
            "waiting-sixty-five",
            "reply-answers",
            "reply-marks-answered",
            "reply-repeat",
            "reply-no-match",
            "reply-earliest",
            "reply-ignores-other-types",
            "reply-ignores-invalid-body",
            "clock-boundary-delivered",
            "clock-undeliverable",
        ],
    ),
    (
        "sync_routes_beyond_the_cap",
        &[
            "route-cut-list",
            "section-cut-count",
            "route-cut-undeliverable",
            "input-sixty-five-sessions",
            "mirror-owns-cut",
            "route-dead-instance",
            "page-first",
            "page-second",
        ],
    ),
    (
        "sync_registration",
        &[
            "register-pid-zero",
            "register-pid-negative",
            "input-pid-above-i32",
            "register-leave-sessions",
            "register-duplicate-thread",
            "register-unknown-member",
            "input-session-unknown-member",
            "input-bad-instance",
            "input-bad-thread",
            "input-bad-status",
            "input-missing-status",
            "input-missing-as-of",
            "input-parent-self",
            "input-null-parent",
            "input-open-seventeen",
            "input-open-bad-id",
            "input-as-of-range",
            "register-refusal-no-state",
            "input-optional-members",
            "input-cwd-cut",
            "register-empty-kept",
            "register-leave",
            "register-seventeenth",
            "register-new-pid-keeps-position",
            "register-unreadable-stat-kept",
            "register-start-mismatch-pruned",
            "register-start-recorded",
            "register-same-process-replaced",
            "register-unknown-start-not-replaced",
            "register-replaced-at-limit",
        ],
    ),
    (
        "send_rejects_input_with_status_two",
        &[
            "reject-not-json",
            "reject-not-utf8",
            "reject-not-array",
            "reject-empty-array",
            "reject-sixty-five",
            "reject-record-rule",
            "reject-role-rule",
            "reject-repeat-id",
            "reject-stream-limit",
            "reject-seventeen-chunks",
            "reject-note-thread",
            "reject-stores-nothing",
            "reject-app-two-chunks",
            "reject-oversize-stdin",
            "stdin-at-limit",
            "oversize-other-commands-status-one",
            "sync-refusal-status-one",
            "thread-kept-on-other-types",
            "encode-failure-status-one",
            "bound-failure-status-one",
            "sixteen-chunks-accepted",
            "pending-bound-status-one",
            "pending-bound-last-entry-accepted",
        ],
    ),
    (
        "send_reserves_stream_with_one_save",
        &[
            "stream-save-failure",
            "stream-not-partly-pending",
            "stream-reserved-together",
        ],
    ),
    (
        "send_refuses_before_reserving_at_state_size_bound",
        &[
            "send-size-bound-status-one",
            "send-size-bound-no-reservation",
            "send-size-bound-exact-fit",
        ],
    ),
    (
        "send_fails_when_save_after_put_fails",
        &[
            "send-submit-save-failure-status-one",
            "send-submit-save-failure-keeps-disk-pending",
        ],
    ),
    (
        "save_failure_removes_temporary_file",
        &["save-failure-removes-temporary-file"],
    ),
    (
        "host_is_cut_at_character_boundary",
        &[
            "host-cut-at-char-boundary",
            "host-at-limit-kept",
            "host-ends-at-nul",
        ],
    ),
    (
        "sync_writes_slots_while_mailbox_is_full",
        &[
            "full-mailbox-slot-writes-continue",
            "full-mailbox-machine-touch",
            "full-mailbox-no-slot-backoff",
            "full-mailbox-pending-reported",
            "full-mailbox-reservations",
        ],
    ),
    (
        "section_sent_at_survives_dropped_slot_entry",
        &[
            "sent-at-kept-after-slot-entry-dropped",
            "sent-at-rises-after-dropped-slot-entry",
            "sent-at-names-capped",
            "sent-at-names-load",
            "sent-at-names-load-bound",
            "sent-at-names-load-name",
            "sent-at-names-load-range",
        ],
    ),
    (
        "retry_without_pending_builds_no_relay",
        &[
            "retry-empty-no-relay",
            "retry-pending-builds-relay",
            "retry-pending-submits",
        ],
    ),
    (
        "sync_with_constant_as_of_takes_no_reservation",
        &[
            "constant-as-of-no-sessions-write",
            "constant-as-of-machine-touch",
            "constant-as-of-reservations",
        ],
    ),
    (
        "sync_clock_steps_back",
        &[
            "hold-clock-back",
            "hold-clock-back-last-millisecond",
            "hold-clock-back-ends",
            "hold-window-bounds",
            "sent-at-rises-clock-back",
            "clock-back-saved-stamps",
            "hold-after-clock-back",
            "sent-at-rises-again",
            "sent-at-rises-without-saved-stamp",
        ],
    ),
    (
        "sync_refreshes_old_envelope",
        &[
            "touch-before-refresh-age",
            "refresh-old-envelope",
            "refresh-new-sent-at",
            "refresh-reserved-before-put",
            "refresh-once",
            "refresh-extension-section",
            "refresh-never-written",
            "resend-never-written-before-refresh-age",
        ],
    ),
    (
        "failing_slot_write_backs_off_through_waits",
        &[
            "slot-503-hour-makes-8-puts",
            "slot-503-hour-failure-count-rises",
            "slot-503-hour-constant-section-one-reservation",
            "slot-503-hour-reports",
            "slot-503-hour-starts-no-queue-backoff",
        ],
    ),
    (
        "failing_slot_write_spends_bounded_reservations",
        &["slot-503-hour-changing-section-spends-8-reservations"],
    ),
    (
        "unanswered_queue_post_backs_off_through_waits",
        &[
            "queue-timeout-hour-makes-601-posts",
            "queue-timeout-hour-next-attempt-5-seconds-later",
            "queue-timeout-call-skips-slot-work",
            "queue-timeout-starts-no-slot-backoff",
            "queue-timeout-other-calls-write-slots",
        ],
    ),
    (
        "full_mailbox_backs_off_under_status_events",
        &[
            "full-mailbox-hour-makes-721-posts",
            "full-mailbox-hour-posts-head-only",
            "full-mailbox-send-in-backoff-makes-no-post",
            "full-mailbox-hour-slot-writes-continue",
            "full-mailbox-sync-chain-makes-one-post",
        ],
    ),
    (
        "queue_backoff_follows_post_results",
        &[
            "queue-status-failure-starts-backoff",
            "sync-pending-skipped-in-queue-backoff",
            "send-queues-during-queue-backoff",
            "queue-backoff-stays-5-seconds",
            "queue-retry-ahead-expired",
            "queue-failure-after-success-starts-backoff",
            "sync-pending-resumes",
            "queue-success-clears-backoff",
            "send-transport-failure-starts-queue-backoff",
            "retry-transport-failure-restarts-queue-backoff",
            "retry-status-failure-restarts-queue-backoff",
            "retry-submits-during-queue-backoff",
            "retry-success-clears-queue-backoff",
            "sync-pending-failure-reported",
            "send-success-clears-queue-backoff",
            "sync-pending-submits-while-unsupported",
        ],
    ),
    (
        "queue_and_slot_backoffs_are_independent",
        &[
            "slot-failure-starts-no-queue-backoff",
            "send-submits-during-slot-backoff",
            "queue-failure-keeps-slot-backoff",
            "sync-submits-pending-during-slot-backoff",
            "queue-success-keeps-slot-backoff",
            "slot-success-keeps-queue-backoff",
            "answered-queue-failure-keeps-slot-work",
            "unanswered-post-skips-slot-work",
            "unanswered-post-starts-no-slot-backoff",
            "slot-work-resumes-in-next-call",
        ],
    ),
    (
        "leave_writes_during_slot_backoff",
        &[
            "sync-makes-no-put-during-slot-backoff",
            "leave-makes-one-put-during-slot-backoff",
            "leave-during-slot-backoff-empties-relay-sections",
        ],
    ),
    (
        "loads_shared_backoff_members_as_slot_backoff",
        &[
            "old-backoff-members-load-as-slot-backoff",
            "old-backoff-members-stop-slot-writes-only",
        ],
    ),
    (
        "sync_reports_whether_sections_were_checked",
        &[
            "sections-checked-after-full-pass",
            "sections-checked-while-held",
            "sections-unchecked-after-failed-write",
            "sections-unchecked-while-retrying",
            "sections-unchecked-while-unsupported",
            "sections-checked-when-reservations-exhausted",
        ],
    ),
    (
        "receive_and_wait_keep_backoffs",
        &[
            "receive-empty-queue-keeps-state-file",
            "receive-batch-keeps-backoffs",
            "wait-failure-keeps-state-file",
            "wait-answer-keeps-state-file",
            "wait-holds-no-lock-during-request",
        ],
    ),
    ("replay_after_prune_is_dropped", &["seq-replay-after-prune"]),
    (
        "prunes_at_count_bound",
        &[
            "prune-count-oldest-delivered",
            "prune-count-new-last",
            "prune-new-reported",
            "prune-count-answered-reported",
        ],
    ),
    ("prunes_at_size_bound", &["prune-size-other-first"]),
    (
        "prunes_two_records_in_one_receive",
        &["prune-size-two-records"],
    ),
    (
        "size_bound_exact_fit_keeps_records",
        &["prune-size-exact-fit"],
    ),
    (
        "prunes_delivered_at_size_bound",
        &["prune-size-delivered-entry"],
    ),
    ("pending_does_not_prune_inbox", &["prune-pending-ignored"]),
    (
        "parses_decimal_offsets",
        &["offset-decimal", "offset-nondigits", "offset-overflow"],
    ),
    (
        "maps_wait_statuses",
        &["wait-ready", "wait-empty", "wait-errors"],
    ),
    (
        "parses_process_start_time",
        &[
            "start-plain",
            "start-spaces-parens",
            "start-short",
            "start-no-paren",
        ],
    ),
    (
        "pair_command_refusals",
        &[
            "pair-unreachable-error",
            "pair-unreachable-no-state",
            "pair-http-origin",
            "pair-control-label",
            "pair-format-label",
            "pair-long-label",
            "pair-existing-state",
        ],
    ),
    (
        "provision_reports_approval_check",
        &["provision-check", "provision-check-shape"],
    ),
    (
        "pair_command_writes_only_editor_state",
        &[
            "pair-files",
            "pair-editor-role",
            "pair-status",
            "pair-state-keys",
            "pair-no-ephemeral",
            "pair-loads",
        ],
    ),
    (
        "pair_command_late_number_leaves_no_state",
        &["late-number-error", "late-number-no-state"],
    ),
    (
        "pair_command_lost_final_message_removes_state",
        &["lost-final-error", "lost-final-no-state"],
    ),
    (
        "live_tests::live_watch_starts_a_lease_and_is_not_stored",
        &[
            "live-watch-not-stored",
            "live-watch-lease",
            "live-lease-private",
        ],
    ),
    (
        "live_tests::live_watch_with_a_wrong_clock_starts_no_lease",
        &[
            "live-watch-clock",
            "live-watch-clock-ahead",
            "live-watch-clock-not-stored",
        ],
    ),
    (
        "live_tests::live_watch_overtaken_by_a_send_is_not_a_replay",
        &["live-late-watch", "live-late-mixed"],
    ),
    (
        "live_tests::live_app_role_keeps_a_watch",
        &["live-app-role"],
    ),
    (
        "live_tests::live_editor_cannot_send_a_watch",
        &["live-editor-send", "live-app-send"],
    ),
    (
        "live_tests::live_lease_bounds",
        &[
            "live-lease-left",
            "live-lease-over",
            "live-lease-clock-back",
            "live-lease-malformed",
            "live-lease-shared-file",
        ],
    ),
    (
        "live_tests::live_boot_is_steady",
        &["live-boot-first", "live-boot-kept", "live-boot-new"],
    ),
    (
        "live_tests::live_description_is_steady",
        &["live-describe-steady", "live-describe-values"],
    ),
    (
        "live_tests::live_sync_reports_the_lease",
        &[
            "live-sync-ms",
            "live-machine-members",
            "live-sync-none",
            "live-machine-steady",
            "live-sync-floor",
            "live-sync-floor-error",
        ],
    ),
    (
        "live_tests::live_sync_without_support_or_slot",
        &[
            "live-sync-unsupported",
            "live-sync-backoff",
            "live-sync-full",
        ],
    ),
    (
        "live_tests::live_section_name_is_reserved",
        &["live-name-refused", "live-name-others", "live-name-saved"],
    ),
    (
        "live_tests::live_block_reservation",
        &[
            "live-block-count",
            "live-block-base",
            "live-block-restart",
            "live-block-short",
            "live-block-floor",
            "live-block-spent",
            "live-block-limit",
        ],
    ),
    ("live_tests::live_slot_is_not_shared", &["live-slot-unique"]),
    (
        "live_tests::live_processes_follow_the_roots",
        &[
            "live-roots-tree",
            "live-roots-reused",
            "live-roots-leader-gone",
            "live-roots-once",
        ],
    ),
    (
        "live_tests::live_busiest_twenty",
        &[
            "live-busiest-cut",
            "live-busiest-first",
            "live-busiest-groups",
        ],
    ),
    (
        "live_tests::live_network_interfaces",
        &["live-network-physical", "live-network-virtual"],
    ),
    (
        "live_tests::live_publishes_until_the_lease_ends",
        &[
            "live-run-ended",
            "live-run-count",
            "live-run-state-lock-free",
            "live-run-pace",
            "live-run-order",
            "live-run-process",
            "live-run-process-cpu",
            "live-run-body",
            "live-run-dead-roots",
        ],
    ),
    (
        "live_tests::live_stops_when_the_input_closes",
        &["live-input-closed"],
    ),
    (
        "live_tests::live_stops_on_a_refused_write_and_a_held_lock",
        &["live-run-refused", "live-run-busy"],
    ),
    (
        "live_tests::live_input_reader_reports_the_end_of_file",
        &["live-input-open", "live-input-end"],
    ),
    (
        "live_tests::live_stops_when_the_lease_file_goes",
        &["live-lease-removed"],
    ),
    (
        "live_tests::live_needs_the_editor_role",
        &["live-app-refused"],
    ),
    (
        "live_tests::live_reports_writes_that_keep_failing",
        &[
            "live-write-error",
            "live-write-error-only",
            "live-write-error-once",
            "live-write-error-between-blocks",
            "live-write-error-reservations",
            "live-write-error-input",
            "live-write-error-input-after-block",
        ],
    ),
    (
        "live_tests::live_network_directions",
        &["live-network-directions"],
    ),
    (
        "live_tests::live_continues_when_the_lease_is_renewed",
        &[
            "live-renewed-blocks",
            "live-renewed-order",
            "live-renewed-instance",
            "live-dead-instance",
        ],
    ),
    (
        "live_tests::live_write_gives_up_after_two_seconds",
        &["live-write-timeout"],
    ),
];
