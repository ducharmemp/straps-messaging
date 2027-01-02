use super::*;
use crate::live::{self, Owned, Root, Running};
use std::{
    os::unix::fs::PermissionsExt,
    sync::{Arc, Mutex},
    time::Instant,
};

fn watch(n: u32) -> Value {
    json!({"type":"machine.watch","id":rid(n),"at":NOW,"body":{}})
}

fn running(pid: i32, parent: i32, group: i32, cpu: u64) -> Running {
    Running {
        pid,
        parent,
        group,
        name: format!("p{pid}"),
        cpu,
        memory: 1,
    }
}

fn owned(roots: &[(i32, i32, u32)], list: &[Running]) -> Vec<(String, i32)> {
    let roots: Vec<Owned> = roots
        .iter()
        .map(|(instance, pid, thread)| Owned {
            instance: *instance,
            root: Root {
                pid: *pid,
                thread: rid(*thread),
            },
        })
        .collect();
    let mut found: Vec<(String, i32)> = live::owned_processes(&roots, list)
        .into_iter()
        .map(|(thread, process)| (thread, process.pid))
        .collect();
    found.sort();
    found
}

#[test]
fn live_watch_starts_a_lease_and_is_not_stored() {
    let mut e = editor();
    let now = now_ms().unwrap();
    e.push(1, now, &[watch(1)]);
    let page = e.receive();
    check(
        "live-watch-not-stored",
        page == json!([]) && e.state.inbox.is_empty(),
    );
    let left = live::lease_left(&e.store.dir, now_ms().unwrap());
    check(
        "live-watch-lease",
        left.is_some_and(|left| (55_000..=60_000).contains(&left)),
    );
    let mode = fs::metadata(e.store.dir.join("live-lease"))
        .unwrap()
        .permissions()
        .mode();
    check("live-lease-private", mode & 0o777 == 0o600);
}

#[test]
fn live_watch_with_a_wrong_clock_starts_no_lease() {
    let mut e = editor();
    let now = now_ms().unwrap();
    e.push(1, now - 301_000, &[watch(1)]);
    e.receive();
    check(
        "live-watch-clock",
        live::lease_left(&e.store.dir, now).is_none(),
    );
    e.push(2, now + 310_000, &[watch(2)]);
    e.receive();
    check(
        "live-watch-clock-ahead",
        live::lease_left(&e.store.dir, now_ms().unwrap()).is_none(),
    );
    check("live-watch-clock-not-stored", e.state.inbox.is_empty());
}

#[test]
fn live_watch_overtaken_by_a_send_is_not_a_replay() {
    let mut e = editor();
    let now = now_ms().unwrap();
    let chat =
        json!({"type":"note.reply","id":rid(2),"at":NOW,"body":{"text":"hi","reply":rid(9)}});
    e.push(6, now, std::slice::from_ref(&chat));
    e.push(5, now, &[watch(1)]);
    e.receive();
    check("live-late-watch", e.state.stale_seq == 0);
    e.push(
        4,
        now,
        &[
            watch(3),
            json!({"type":"note.reply","id":rid(4),"at":NOW,"body":{"text":"x","reply":rid(9)}}),
        ],
    );
    e.receive();
    check("live-late-mixed", e.state.stale_seq == 1);
}

#[test]
fn live_app_role_keeps_a_watch() {
    let mut a = app();
    a.push(1, now_ms().unwrap(), &[watch(1)]);
    a.receive();
    check(
        "live-app-role",
        a.state.inbox.len() == 1 && live::lease_left(&a.store.dir, now_ms().unwrap()).is_none(),
    );
}

#[test]
fn live_editor_cannot_send_a_watch() {
    let mut e = editor();
    let input = json!([{"type":"machine.watch","body":{}}]);
    check("live-editor-send", e.send(input.clone(), NOW).is_err());
    let mut a = app();
    check("live-app-send", a.send(input, NOW).is_ok());
}

#[test]
fn live_lease_bounds() {
    let e = editor();
    let file = e.store.dir.join("live-lease");
    live::watched(&e.store.dir, NOW, NOW);
    check(
        "live-lease-left",
        live::lease_left(&e.store.dir, NOW + 1) == Some(59_999),
    );
    check(
        "live-lease-over",
        live::lease_left(&e.store.dir, NOW + 60_000).is_none(),
    );
    check(
        "live-lease-clock-back",
        live::lease_left(&e.store.dir, NOW - 1).is_none(),
    );
    fs::write(&file, "x").unwrap();
    check(
        "live-lease-malformed",
        live::lease_left(&e.store.dir, NOW).is_none(),
    );
    fs::write(&file, (NOW + 5).to_string()).unwrap();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
    check(
        "live-lease-shared-file",
        live::lease_left(&e.store.dir, NOW).is_none(),
    );
}

#[test]
fn live_boot_is_steady() {
    let e = editor();
    let dir = &e.store.dir;
    check(
        "live-boot-first",
        live::steady_boot(dir, 100_000) == 100_000,
    );
    check("live-boot-kept", live::steady_boot(dir, 104_999) == 100_000);
    check("live-boot-new", live::steady_boot(dir, 105_000) == 105_000);
}

#[test]
fn live_description_is_steady() {
    let e = editor();
    let first = live::describe(&e.store.dir);
    check(
        "live-describe-steady",
        first == live::describe(&e.store.dir),
    );
    check(
        "live-describe-values",
        first["cores"].as_u64() > Some(0)
            && first["memory"].as_u64() > Some(0)
            && first["os"] != "",
    );
}

fn sync_live(e: &mut Side, lease_ms: Option<u64>, now: u64, system: u64) -> Value {
    let bytes = serde_json::to_vec(&registration(&instance(1), vec![])).unwrap();
    let local = Local {
        now_ms: now,
        host: "testhost",
        stat: &no_stat,
        system: json!({"cores": system}),
        lease_ms,
    };
    let result = sync(&e.store, &mut e.state, &mut e.fake, &bytes, &local).unwrap();
    e.reload();
    result
}

#[test]
fn live_sync_reports_the_lease() {
    let mut e = editor();
    let first = sync_live(&mut e, Some(7), NOW, 1);
    check("live-sync-ms", first["live_ms"] == 7);
    let machine = e.section("machine").body;
    check(
        "live-machine-members",
        machine["live"] == true && machine["system"] == json!({"cores":1}),
    );
    let used = e.state.reservations;
    check(
        "live-sync-none",
        sync_live(&mut e, None, NOW + 10_000, 1)
            .get("live_ms")
            .is_none(),
    );
    check("live-machine-steady", e.state.reservations == used);
    e.state.reservations = LIMIT - live::RESERVE_FLOOR;
    e.save();
    let floor = sync_live(&mut e, Some(7), NOW + 20_000, 1);
    check("live-sync-floor", floor.get("live_ms").is_none());
    check(
        "live-sync-floor-error",
        floor["section_errors"]
            == json!([{"name":"stats","error":"10 percent of the send reservations or fewer remain"}]),
    );
}

#[test]
fn live_sync_without_support_or_slot() {
    let mut e = editor();
    e.fake.slot_answer = 404;
    check(
        "live-sync-unsupported",
        sync_live(&mut e, Some(7), NOW, 1).get("live_ms").is_none(),
    );
    let mut e = editor();
    e.fake.slot_answer = 500;
    check(
        "live-sync-backoff",
        sync_live(&mut e, Some(7), NOW, 1)["live_ms"] == 7 && e.state.slots_retry_ms > NOW,
    );
    let mut e = editor();
    sync_live(&mut e, None, NOW, 1);
    let slot = e.state.slots["machine"].clone();
    for n in 2..SLOTS {
        e.state
            .slots
            .insert(format!("x{n}"), Slot { n, ..slot.clone() });
    }
    e.save();
    let full = sync_live(&mut e, Some(7), NOW + 1, 1);
    check(
        "live-sync-full",
        full.get("live_ms").is_none() && full["section_errors"][0]["name"] == "stats",
    );
}

#[test]
fn live_section_name_is_reserved() {
    let mut e = editor();
    let mut input = registration(&instance(1), vec![]);
    input["sections"] = json!({"stats":{"a":1},"other":{"b":2}});
    let result = e.sync_with(input, NOW, &no_stat).unwrap();
    check(
        "live-name-refused",
        result["section_errors"][0]["name"] == "stats",
    );
    check(
        "live-name-others",
        e.state.slots.contains_key("other") && !e.state.slots.contains_key("stats"),
    );
    e.state.instances[0]
        .sections
        .insert("stats".into(), Object::new());
    e.save();
    let bytes = e.state.reservations;
    e.sync_with(registration(&instance(2), vec![]), NOW + 10_000, &no_stat)
        .unwrap();
    check(
        "live-name-saved",
        !e.state.slots.contains_key("stats") && e.state.reservations > bytes,
    );
}

#[test]
fn live_block_reservation() {
    let mut e = editor();
    e.state.section_sent_at.insert("stats".into(), NOW + 50);
    let block = live::reserve_block(&e.store, &mut e.state, NOW, 60_000)
        .unwrap()
        .unwrap();
    e.reload();
    check(
        "live-block-count",
        block.count == 30 && e.state.reservations == 30,
    );
    check(
        "live-block-base",
        block.base == NOW + 51 && e.state.section_sent_at["stats"] == NOW + 80,
    );
    let again = live::reserve_block(&e.store, &mut e.state, NOW, 5_000)
        .unwrap()
        .unwrap();
    check(
        "live-block-restart",
        again.base == NOW + 81 && again.n == block.n && again.count == 2,
    );
    check(
        "live-block-short",
        live::reserve_block(&e.store, &mut e.state, NOW, 1_999)
            .unwrap()
            .is_none(),
    );
    e.state.reservations = LIMIT - live::RESERVE_FLOOR - 3;
    let last = live::reserve_block(&e.store, &mut e.state, NOW, 60_000)
        .unwrap()
        .unwrap();
    check(
        "live-block-floor",
        last.count == 3 && e.store.load().is_ok(),
    );
    check(
        "live-block-spent",
        live::reserve_block(&e.store, &mut e.state, NOW, 60_000)
            .unwrap()
            .is_none(),
    );
    e.state.reservations = LIMIT;
    check(
        "live-block-limit",
        live::reserve_block(&e.store, &mut e.state, NOW, 60_000)
            .unwrap()
            .is_none(),
    );
}

#[test]
fn live_slot_is_not_shared() {
    let mut e = editor();
    let block = live::reserve_block(&e.store, &mut e.state, NOW, 60_000)
        .unwrap()
        .unwrap();
    sync_live(&mut e, None, NOW + 1, 1);
    check(
        "live-slot-unique",
        e.state.slots.len() == 3 && e.fake.slot_puts.iter().all(|(n, _, _)| *n != block.n),
    );
}

#[test]
fn live_processes_follow_the_roots() {
    let list = [
        running(10, 1, 10, 0),
        running(20, 10, 20, 0),
        running(21, 20, 20, 0),
        running(22, 21, 22, 0),
        running(23, 1, 20, 0),
        running(30, 10, 30, 0),
        running(40, 1, 40, 0),
    ];
    let one = rid(1);
    check(
        "live-roots-tree",
        owned(&[(10, 20, 1)], &list) == [20, 21, 22, 23].map(|pid| (one.clone(), pid)),
    );
    check("live-roots-reused", owned(&[(10, 40, 1)], &list).is_empty());
    check(
        "live-roots-leader-gone",
        owned(&[(10, 20, 1)], &list[2..5]) == [21, 22, 23].map(|pid| (one.clone(), pid)),
    );
    check(
        "live-roots-once",
        owned(&[(10, 20, 1), (10, 20, 2)], &list).len() == 4,
    );
}

#[test]
fn live_busiest_twenty() {
    let all: Vec<(String, Running)> = (0..25)
        .map(|n| (rid(n % 2), running(100 + n as i32, 1, 1, n.into())))
        .collect();
    let (sessions, cut) = live::busiest(all);
    let sessions = sessions.as_array().unwrap();
    let count: usize = sessions
        .iter()
        .map(|s| s["processes"].as_array().unwrap().len())
        .sum();
    check("live-busiest-cut", cut == 5 && count == 20);
    check(
        "live-busiest-first",
        sessions[0]["processes"][0] == json!({"pid":124,"name":"p124","cpu":24,"memory":1}),
    );
    check(
        "live-busiest-groups",
        sessions.len() == 2 && sessions[0]["thread"] == rid(0),
    );
}

#[test]
fn live_network_interfaces() {
    let names = ["lo", "eth0", "tailscale0"];
    check(
        "live-network-physical",
        live::counted(&names, &|name| name == "eth0") == ["eth0"],
    );
    check(
        "live-network-virtual",
        live::counted(&names, &|_| false) == ["eth0", "tailscale0"],
    );
}

type Put = (u64, String, String, Instant);
type OpenInput = Option<(std::sync::mpsc::Sender<()>, usize)>;

#[derive(Clone, Default)]
struct Slots {
    puts: Arc<Mutex<Vec<Put>>>,
    answers: Arc<Mutex<VecDeque<Result<u16>>>>,
    state_lock: Option<PathBuf>,
    lease: Option<(PathBuf, usize)>,
    input: Arc<Mutex<OpenInput>>,
    held: Arc<Mutex<bool>>,
}

impl Relay for Slots {
    fn put(&mut self, _: &Pending) -> Result<u16> {
        unreachable!()
    }
    fn batch(&mut self) -> Result<Vec<Head>> {
        unreachable!()
    }
    fn ack(&mut self, _: &str) -> Result<()> {
        unreachable!()
    }
    fn put_slot(&mut self, n: u64, id: &str, envelope: &str) -> Result<u16> {
        self.puts
            .lock()
            .unwrap()
            .push((n, id.into(), envelope.into(), Instant::now()));
        if let Some(path) = &self.state_lock
            && open_private(path).unwrap().try_lock_exclusive().is_err()
        {
            *self.held.lock().unwrap() = true;
        }
        if let Some((path, writes)) = &self.lease
            && self.puts.lock().unwrap().len() == *writes
        {
            fs::remove_file(path).unwrap();
        }
        let written = self.puts.lock().unwrap().len();
        self.input
            .lock()
            .unwrap()
            .take_if(|(_, writes)| *writes == written);
        self.answers.lock().unwrap().pop_front().unwrap_or(Ok(204))
    }
}

fn lease(dir: &Path, left: u64) {
    let now = now_ms().unwrap();
    live::watched(dir, now, now + left - live::LEASE_MS);
}

fn released(e: Side) -> (Temp, Pairing) {
    let Side {
        temp, store, peer, ..
    } = e;
    drop(store);
    (temp, peer)
}

#[test]
fn live_publishes_until_the_lease_ends() {
    let mut e = editor();
    let mut child = Command::new("sh")
        .args(["-c", "sleep 2.5; exec yes"])
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let me = std::process::id() as i32;
    e.state.instances.push(Instance {
        id: instance(1),
        pid: me,
        start: None,
        mirror: true,
        cwd: String::new(),
        sessions: vec![],
        sections: BTreeMap::new(),
    });
    e.save();
    let roots = e.store.dir.join(format!("roots-{}.json", instance(1)));
    let dead = e.store.dir.join(format!("roots-{}.json", instance(2)));
    let unfinished = e
        .store
        .dir
        .join(format!("roots-{}.json.7.tmp", instance(2)));
    for file in [&roots, &dead, &unfinished] {
        fs::write(
            file,
            json!({"roots":[{"pid":child.id(),"thread":rid(7)}]}).to_string(),
        )
        .unwrap();
        fs::set_permissions(file, fs::Permissions::from_mode(0o600)).unwrap();
    }
    let (temp, peer) = released(e);
    lease(&temp.0, 8_500);
    let (_open, input) = std::sync::mpsc::channel();
    let slots = Slots {
        state_lock: Some(temp.0.join("lock")),
        ..Slots::default()
    };
    slots
        .answers
        .lock()
        .unwrap()
        .extend([Err("timeout".into()), Ok(429)]);
    let result = live::run(&temp.0, &input, |_| Ok(slots.clone())).unwrap();
    child.kill().unwrap();
    child.wait().unwrap();
    check("live-run-ended", result == json!({"status":"ended"}));
    let puts = slots.puts.lock().unwrap();
    check("live-run-count", (3..=4).contains(&puts.len()));
    check("live-run-state-lock-free", !*slots.held.lock().unwrap());
    check(
        "live-run-pace",
        puts.windows(2)
            .all(|pair| (1_000..4_000).contains(&(pair[1].3 - pair[0].3).as_millis())),
    );
    let key = key_from_hex(&peer.receive.key).unwrap();
    let sections: Vec<Section> = puts
        .iter()
        .map(|(_, id, envelope, _)| {
            decode_section(&key, &peer.context(id, false), envelope).unwrap()
        })
        .collect();
    check(
        "live-run-order",
        sections
            .windows(2)
            .all(|pair| pair[0].sent_at < pair[1].sent_at),
    );
    let last = sections.last().unwrap();
    let body = &last.body;
    check(
        "live-run-process",
        body["sessions"]
            == json!([{"thread":rid(7),"processes":[body["sessions"][0]["processes"][0]]}])
            && body["sessions"][0]["processes"][0]["name"] == "yes",
    );
    check(
        "live-run-process-cpu",
        body["sessions"][0]["processes"][0]["cpu"].as_u64() > Some(0),
    );
    check(
        "live-run-body",
        last.name == "stats"
            && body["cpu"].as_u64() <= Some(100)
            && !body["cores"].as_array().unwrap().is_empty()
            && body["memory"]["used"].as_u64() > Some(0),
    );
    check(
        "live-run-dead-roots",
        roots.exists() && !dead.exists() && !unfinished.exists(),
    );
}

#[test]
fn live_stops_when_the_input_closes() {
    let (temp, _peer) = released(editor());
    lease(&temp.0, 60_000);
    let (open, input) = std::sync::mpsc::channel::<()>();
    let slots = Slots::default();
    let started = Instant::now();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(900));
        drop(open);
    });
    let result = live::run(&temp.0, &input, |_| Ok(slots.clone())).unwrap();
    check(
        "live-input-closed",
        result["status"] == "ended" && started.elapsed() < Duration::from_millis(1_900),
    );
}

#[test]
fn live_stops_on_a_refused_write_and_a_held_lock() {
    for status in [401, 404, 405] {
        let (temp, _peer) = released(editor());
        lease(&temp.0, 60_000);
        let (_open, input) = std::sync::mpsc::channel();
        let slots = Slots::default();
        slots.answers.lock().unwrap().push_back(Ok(status));
        let result = live::run(&temp.0, &input, |_| Ok(slots.clone())).unwrap();
        check("live-run-refused", result["status"] == "failed");
    }
    let (temp, _peer) = released(editor());
    lease(&temp.0, 60_000);
    let held = open_private(&temp.0.join("live.lock")).unwrap();
    held.lock_exclusive().unwrap();
    let (_open, input) = std::sync::mpsc::channel();
    let result = live::run(&temp.0, &input, |_| Ok(Slots::default())).unwrap();
    check("live-run-busy", result == json!({"status":"busy"}));
}

#[test]
fn live_input_reader_reports_the_end_of_file() {
    let (open, input) = std::os::unix::net::UnixStream::pair().unwrap();
    let closed = live::until_closed(input);
    let wait = Duration::from_millis(100);
    check(
        "live-input-open",
        closed.recv_timeout(wait) == Err(std::sync::mpsc::RecvTimeoutError::Timeout),
    );
    drop(open);
    check(
        "live-input-end",
        closed.recv_timeout(Duration::from_secs(5))
            == Err(std::sync::mpsc::RecvTimeoutError::Disconnected),
    );
}

#[test]
fn live_stops_when_the_lease_file_goes() {
    let (temp, _peer) = released(editor());
    lease(&temp.0, 60_000);
    let (_open, input) = std::sync::mpsc::channel();
    let slots = Slots {
        lease: Some((temp.0.join("live-lease"), 1)),
        ..Slots::default()
    };
    let result = live::run(&temp.0, &input, |_| Ok(slots.clone())).unwrap();
    check(
        "live-lease-removed",
        result["status"] == "ended" && slots.puts.lock().unwrap().len() == 1,
    );
}

#[test]
fn live_needs_the_editor_role() {
    let (temp, _peer) = released(app());
    lease(&temp.0, 60_000);
    let (_open, input) = std::sync::mpsc::channel();
    let refused = live::run(&temp.0, &input, |_| Ok(Slots::default())).is_err();
    let state = Store::open(&temp.0).unwrap().load().unwrap();
    check("live-app-refused", refused && state.reservations == 0);
}

#[test]
fn live_write_gives_up_after_two_seconds() {
    let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let (mut pairing, _) = pairings();
    pairing.origin = format!("https://{}", silent.local_addr().unwrap());
    let started = Instant::now();
    let failed = live::connect(&pairing)
        .unwrap()
        .put_slot(0, &rid(1), "x")
        .is_err();
    check(
        "live-write-timeout",
        failed && (1_500..6_000).contains(&started.elapsed().as_millis()),
    );
}

#[test]
fn live_network_directions() {
    check(
        "live-network-directions",
        live::network_rates(&[(2_000, 400), (4_000, 600)], Duration::from_secs(2))
            == json!({"rx":3_000,"tx":500}),
    );
}

#[test]
fn live_continues_when_the_lease_is_renewed() {
    let (temp, peer) = released(editor());
    let mut child = Command::new("sleep").arg("30").spawn().unwrap();
    lease(&temp.0, 5_000);
    let (_open, input) = std::sync::mpsc::channel();
    let slots = Slots::default();
    let dir = temp.0.clone();
    let pid = child.id();
    let renewal = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(1_000));
        let store = Store::open(&dir).unwrap();
        let mut state = store.load().unwrap();
        for (n, start) in [(1, None), (2, Some(1))] {
            state.instances.push(Instance {
                id: instance(n),
                pid: std::process::id() as i32,
                start,
                mirror: true,
                cwd: String::new(),
                sessions: vec![],
                sections: BTreeMap::new(),
            });
            let roots = dir.join(format!("roots-{}.json", instance(n)));
            fs::write(
                &roots,
                json!({"roots":[{"pid":pid,"thread":rid(n)}]}).to_string(),
            )
            .unwrap();
            fs::set_permissions(&roots, fs::Permissions::from_mode(0o600)).unwrap();
        }
        store.save(&state).unwrap();
        lease(&dir, 9_000);
    });
    let result = live::run(&temp.0, &input, |_| Ok(slots.clone())).unwrap();
    renewal.join().unwrap();
    child.kill().unwrap();
    child.wait().unwrap();
    let key = key_from_hex(&peer.receive.key).unwrap();
    let sections: Vec<Section> = slots
        .puts
        .lock()
        .unwrap()
        .iter()
        .map(|(_, id, envelope, _)| {
            decode_section(&key, &peer.context(id, false), envelope).unwrap()
        })
        .collect();
    let threads = |section: &Section| -> Vec<String> {
        section.body["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .map(|session| session["thread"].as_str().unwrap().to_owned())
            .collect()
    };
    check(
        "live-renewed-blocks",
        result["status"] == "ended" && sections.len() >= 4,
    );
    check(
        "live-renewed-order",
        sections
            .windows(2)
            .all(|pair| pair[0].sent_at < pair[1].sent_at),
    );
    check(
        "live-renewed-instance",
        threads(sections.last().unwrap()) == [rid(1)],
    );
    check(
        "live-dead-instance",
        sections
            .iter()
            .all(|section| !threads(section).contains(&rid(2))),
    );
}

#[derive(PartialEq)]
enum Stop {
    Lease,
    Input,
    Reservations,
}

fn end_after(answers: &[u16], block: u64, stop: Stop) -> serde_json::Value {
    let mut e = editor();
    e.state.reservations = LIMIT - live::RESERVE_FLOOR - block;
    e.save();
    let (temp, _peer) = released(e);
    lease(&temp.0, 60_000);
    let (open, input) = std::sync::mpsc::channel();
    let writes = answers.len();
    let closes = if stop == Stop::Input {
        writes
    } else {
        usize::MAX
    };
    let slots = Slots {
        lease: (stop == Stop::Lease).then(|| (temp.0.join("live-lease"), writes)),
        input: Arc::new(Mutex::new(Some((open, closes)))),
        ..Slots::default()
    };
    slots
        .answers
        .lock()
        .unwrap()
        .extend(answers.iter().map(|status| Ok(*status)));
    let result = live::run(&temp.0, &input, |_| Ok(slots.clone())).unwrap();
    assert_eq!(slots.puts.lock().unwrap().len(), writes);
    result
}

#[test]
fn live_reports_writes_that_keep_failing() {
    let failed = json!({"status":"failed","error":"relay slot write returned 500"});
    check(
        "live-write-error",
        end_after(&[204, 500, 500, 500], 30, Stop::Lease) == failed,
    );
    check(
        "live-write-error-only",
        end_after(&[500], 30, Stop::Lease) == failed,
    );
    check(
        "live-write-error-once",
        end_after(&[204, 500], 30, Stop::Lease)["status"] == "ended",
    );
    check(
        "live-write-error-between-blocks",
        end_after(&[500], 1, Stop::Lease) == failed,
    );
    check(
        "live-write-error-reservations",
        end_after(&[500], 1, Stop::Reservations) == failed,
    );
    check(
        "live-write-error-input",
        end_after(&[500], 30, Stop::Input) == failed,
    );
    check(
        "live-write-error-input-after-block",
        end_after(&[500], 1, Stop::Input) == failed,
    );
}
