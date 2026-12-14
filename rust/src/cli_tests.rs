use super::*;
use openssl::sha::sha256;
use std::{
    collections::VecDeque,
    process::{Command, Stdio},
};
use straps_message_client::document::hex;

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
    heads: VecDeque<Head>,
    puts: Vec<(String, String)>,
    fail_put: bool,
    fail_ack: bool,
    store: PathBuf,
    ack_attempts: usize,
    committed_before_ack: bool,
}
impl Fake {
    fn new(store: &Store) -> Self {
        Self {
            heads: VecDeque::new(),
            puts: vec![],
            fail_put: false,
            fail_ack: false,
            store: store.dir.clone(),
            ack_attempts: 0,
            committed_before_ack: true,
        }
    }
}
impl Relay for Fake {
    fn put(&mut self, value: &Pending) -> Result<()> {
        self.puts.push((value.id.clone(), value.envelope.clone()));
        if self.fail_put {
            Err("test send failure".into())
        } else {
            Ok(())
        }
    }
    fn peek(&mut self) -> Result<Option<Head>> {
        Ok(self.heads.front().map(|h| Head {
            id: h.id.clone(),
            ack: h.ack.clone(),
            envelope: h.envelope.clone(),
        }))
    }
    fn ack(&mut self, _: &str) -> Result<()> {
        self.ack_attempts += 1;
        let state: State = serde_json::from_slice(&fs::read(self.store.join("state.json"))?)?;
        self.committed_before_ack &= state
            .inbox
            .iter()
            .any(|m| m.id == self.heads.front().unwrap().id);
        if self.fail_ack {
            return Err("test ack failure".into());
        }
        self.heads.pop_front();
        Ok(())
    }
}

#[test]
fn lifecycle() {
    let temp = Temp::new();
    let store = Store::open(&temp.0).unwrap();
    let (editor, app) = pairings();
    store.init(editor.clone()).unwrap();
    let mut state = store.load().unwrap();
    check("no-overwrite", store.init(app.clone()).is_err());
    check(
        "directory-private",
        fs::metadata(&temp.0).unwrap().mode() & 0o077 == 0,
    );
    check(
        "file-private",
        fs::metadata(temp.0.join("state.json")).unwrap().mode() & 0o077 == 0,
    );
    let payload = Payload {
        text: "message".into(),
        reply_to: Some("a".repeat(32)),
        from: None,
        thread_id: None,
    };
    reserve(&store, &mut state, &payload).unwrap();
    check(
        "reservation-durable",
        store.load().unwrap().reservations == 1,
    );
    let mut fake = Fake::new(&store);
    fake.fail_put = true;
    check(
        "send-failure",
        retry(&store, &mut state, &mut fake).is_err(),
    );
    state = store.load().unwrap();
    check("pending-durable", state.pending.len() == 1);
    fake.fail_put = false;
    retry(&store, &mut state, &mut fake).unwrap();
    check(
        "exact-retry",
        fake.puts.len() == 2 && fake.puts[0] == fake.puts[1],
    );
    check("pending-removed", store.load().unwrap().pending.is_empty());
    let received = decode(
        &key_from_hex(&app.receive.key).unwrap(),
        &app.context(&fake.puts[0].0, false),
        &fake.puts[0].1,
    )
    .unwrap();
    check("payload", received == payload);
    state.reservations = LIMIT;
    check(
        "reservation-limit",
        reserve(&store, &mut state, &payload).is_err(),
    );
    state.reservations = 0;
    let oversized = Payload {
        text: "\0".repeat(8192),
        reply_to: None,
        from: None,
        thread_id: None,
    };
    check(
        "encode-failure",
        reserve(&store, &mut state, &oversized).is_err(),
    );
    check(
        "consumed-before-encrypt",
        store.load().unwrap().reservations == 1 && state.pending.is_empty(),
    );
    let id = "b".repeat(32);
    let envelope = encode(
        &key_from_hex(&app.send.key).unwrap(),
        &app.context(&id, true),
        &payload,
    )
    .unwrap();
    fake.heads.push_back(Head {
        id: id.clone(),
        ack: "c".repeat(32),
        envelope,
    });
    fake.fail_ack = true;
    check(
        "ack-failure",
        receive(&store, &mut state, &mut fake).is_err(),
    );
    check(
        "commit-before-ack",
        fake.committed_before_ack && store.load().unwrap().inbox.len() == 1,
    );
    state = store.load().unwrap();
    check(
        "reply-after-ack-error",
        reply(&state, payload.reply_to.as_deref().unwrap()).unwrap()
            == serde_json::json!({"id":id,"text":payload.text,"reply_to":payload.reply_to}),
    );
    fake.fail_ack = false;
    receive(&store, &mut state, &mut fake).unwrap();
    check(
        "dedup",
        store.load().unwrap().inbox.len() == 1 && fake.heads.is_empty(),
    );
    let envelope = encode(
        &key_from_hex(&app.send.key).unwrap(),
        &app.context(&id, true),
        &payload,
    )
    .unwrap();
    fake.heads.push_back(Head {
        id: "d".repeat(32),
        ack: "c".repeat(32),
        envelope,
    });
    check(
        "id-mismatch",
        receive(&store, &mut state, &mut fake).is_err(),
    );
    check(
        "invalid-left-queued",
        fake.heads.len() == 1 && state.inbox.len() == 1,
    );
    fake.heads.front_mut().unwrap().envelope = "invalid".into();
    check(
        "invalid-envelope",
        receive(&store, &mut state, &mut fake).is_err(),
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
        editor.send.key != editor.receive.key && editor.send.token != app.receive.token,
    );
}

#[test]
fn tracked_send_isolates_pending() {
    let temp = Temp::new();
    let store = Store::open(&temp.0).unwrap();
    store.init(pairings().0).unwrap();
    let mut state = store.load().unwrap();
    let payload = Payload {
        text: "request".into(),
        reply_to: None,
        from: None,
        thread_id: None,
    };
    reserve(&store, &mut state, &payload).unwrap();
    let old = serde_json::to_value(&state.pending).unwrap();
    let index = reserve(&store, &mut state, &payload).unwrap();
    let saved = store.load().unwrap();
    let new = &saved.pending[1];
    let mut fake = Fake::new(&store);
    fake.fail_put = true;
    check(
        "tracked-error",
        send_tracked(&store, &mut state, &mut fake, index).is_err(),
    );
    check(
        "tracked-error-retained",
        serde_json::to_value(store.load().unwrap().pending).unwrap()
            == serde_json::to_value(saved.pending.as_slice()).unwrap(),
    );
    fake.fail_put = false;
    let status = send_tracked(&store, &mut state, &mut fake, index).unwrap();
    check(
        "tracked-status",
        status == serde_json::json!({"status":"sent","id":new.id}),
    );
    check(
        "tracked-submitted",
        fake.puts == vec![(new.id.clone(), new.envelope.clone()); 2],
    );
    check(
        "tracked-older-retained",
        serde_json::to_value(store.load().unwrap().pending).unwrap() == old,
    );
}
#[test]
fn titled_send_and_receive() {
    let temp = Temp::new();
    let store = Store::open(&temp.0).unwrap();
    let (editor, app) = pairings();
    let bytes = br#"{"text":"message","from":"session title"}"#;
    check(
        "ordinary-editor-from",
        send_input(bytes, "send", &editor).is_err(),
    );
    check(
        "tracked-app-from",
        send_input(bytes, "send-tracked", &app).is_err(),
    );
    check(
        "ordinary-app-from",
        send_input(bytes, "send", &app).is_err(),
    );
    check(
        "tracked-null-from",
        send_input(
            br#"{"text":"message","from":null}"#,
            "send-tracked",
            &editor,
        )
        .is_err(),
    );
    let untitled = br#"{"text":"message"}"#;
    check(
        "untitled-still-accepted",
        [&editor, &app].iter().all(|p| {
            ["send", "send-tracked"]
                .iter()
                .all(|cmd| send_input(untitled, cmd, p).is_ok())
        }),
    );
    let payload = send_input(bytes, "send-tracked", &editor).unwrap();
    check(
        "tracked-editor-from",
        payload.from.as_deref() == Some("session title"),
    );
    let threaded = br#"{"text":"message","from":"session title","thread_id":"0123456789abcdef0123456789abcdef"}"#;
    check(
        "ordinary-thread",
        send_input(threaded, "send", &editor).is_err(),
    );
    check(
        "app-thread",
        send_input(threaded, "send-tracked", &app).is_err(),
    );
    let no_title = br#"{"text":"message","thread_id":"0123456789abcdef0123456789abcdef"}"#;
    check(
        "thread-needs-from",
        send_input(no_title, "send-tracked", &editor).is_err(),
    );
    let payload = send_input(threaded, "send-tracked", &editor).unwrap();
    store.init(app).unwrap();
    let mut state = store.load().unwrap();
    let legacy = serde_json::json!({"id":"a".repeat(32),"text":"old"});
    state
        .inbox
        .push(serde_json::from_value(legacy.clone()).unwrap());
    let id = "b".repeat(32);
    let mut fake = Fake::new(&store);
    fake.heads.push_back(Head {
        envelope: encode(
            &key_from_hex(&editor.send.key).unwrap(),
            &editor.context(&id, true),
            &payload,
        )
        .unwrap(),
        ack: "c".repeat(32),
        id: id.clone(),
    });
    let page = receive(&store, &mut state, &mut fake).unwrap();
    check("receive-from", page[0]["from"] == "session title");
    check(
        "receive-thread",
        page[0]["thread_id"] == "0123456789abcdef0123456789abcdef",
    );
    check("receive-id", page[0]["id"] == id);
    check("receive-text", page[0]["text"] == "message");
    let mut saved = store.load().unwrap();
    check("saved-inbox-from", inbox_page(&saved, 0).unwrap() == page);
    check("legacy-record", page[1] == legacy);
    let mut null = page[0].clone();
    null["thread_id"] = serde_json::Value::Null;
    check(
        "null-saved-thread",
        serde_json::from_value::<Message>(null).is_err(),
    );
    saved.inbox[1].thread_id = Some("A".repeat(32));
    check("invalid-saved-thread", inbox_page(&saved, 0).is_err());
    saved.inbox[1].thread_id = Some("a".repeat(32));
    saved.inbox[1].from = None;
    check("untitled-saved-thread", inbox_page(&saved, 0).is_err());
    saved.inbox[1].thread_id = None;
    saved.inbox[1].from = Some("invalid\n".into());
    check("invalid-saved-from", inbox_page(&saved, 0).is_err());
    saved.inbox[1].from = Some("title".into());
    saved.pairing = editor;
    check("editor-saved-from", inbox_page(&saved, 0).is_err());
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
fn inbox_pages_preserve_replay_history() {
    let temp = Temp::new();
    let store = Store::open(&temp.0).unwrap();
    let (editor, app) = pairings();
    store.init(editor).unwrap();
    let mut state = store.load().unwrap();
    let mut fake = Fake::new(&store);
    let text = "\0".repeat(MAX_TEXT - 128) + &"a".repeat(128);
    let payload = Payload {
        text,
        reply_to: Some("c".repeat(32)),
        from: None,
        thread_id: None,
    };
    let head = |number: u32| {
        let id = format!("{number:032x}");
        let envelope = encode(
            &key_from_hex(&app.send.key).unwrap(),
            &app.context(&id, true),
            &payload,
        )
        .unwrap();
        Head {
            id,
            ack: "d".repeat(32),
            envelope,
        }
    };
    fake.heads.extend((0..19).map(head));
    let newest = receive(&store, &mut state, &mut fake).unwrap();
    let page = newest.as_array().unwrap();
    check("receive-page-size", page.len() == 16);
    check(
        "receive-page-order",
        page.iter()
            .map(|entry| entry["id"].as_str().unwrap().to_owned())
            .eq((3..19).rev().map(|number| format!("{number:032x}"))),
    );
    check(
        "receive-page-escapes",
        newest.to_string().len() + 1 < 1 << 20,
    );
    state = store.load().unwrap();
    check("inbox-first-page", inbox_page(&state, 0).unwrap() == newest);
    check(
        "reply-first-buried",
        reply(&state, &"c".repeat(32)).unwrap()["id"] == format!("{:032x}", 0),
    );
    check(
        "reply-no-match",
        reply(&state, &state.inbox[0].id).unwrap().is_null(),
    );
    let older = inbox_page(&state, 16).unwrap();
    check(
        "inbox-older-page",
        older
            .as_array()
            .unwrap()
            .iter()
            .map(|entry| entry["id"].as_str().unwrap().to_owned())
            .eq((0..3).rev().map(|number| format!("{number:032x}"))),
    );
    check(
        "inbox-past-end",
        inbox_page(&state, 20).unwrap() == serde_json::json!([]),
    );
    fake.heads.push_back(head(0));
    let after_replay = receive(&store, &mut state, &mut fake).unwrap();
    check(
        "inbox-old-replay",
        after_replay == newest && fake.heads.is_empty() && store.load().unwrap().inbox.len() == 19,
    );
    let moved = Temp::new();
    fs::rename(&store.dir, &moved.0).unwrap();
    fake.heads.push_back(head(0));
    let attempts_before_sync_failure = fake.ack_attempts;
    check(
        "duplicate-sync-failure",
        receive(&store, &mut state, &mut fake).is_err()
            && fake.ack_attempts == attempts_before_sync_failure,
    );
}

#[test]
fn counterfactuals() {
    if env::var_os("STRAPS_CLI_INVERT").is_some() {
        return;
    }
    for (test, name) in [
        "no-overwrite",
        "directory-private",
        "file-private",
        "reservation-durable",
        "send-failure",
        "pending-durable",
        "exact-retry",
        "pending-removed",
        "payload",
        "reservation-limit",
        "encode-failure",
        "consumed-before-encrypt",
        "ack-failure",
        "commit-before-ack",
        "reply-after-ack-error",
        "dedup",
        "id-mismatch",
        "invalid-left-queued",
        "invalid-envelope",
        "https-origin",
        "canonical-origin",
        "provision-digest",
        "provision-independent",
    ]
    .into_iter()
    .map(|name| ("cli_tests::lifecycle", name))
    .chain(
        [
            "tracked-error",
            "tracked-error-retained",
            "tracked-status",
            "tracked-submitted",
            "tracked-older-retained",
        ]
        .into_iter()
        .map(|name| ("cli_tests::tracked_send_isolates_pending", name)),
    )
    .chain(
        [
            "receive-page-size",
            "receive-page-order",
            "receive-page-escapes",
            "inbox-first-page",
            "reply-first-buried",
            "reply-no-match",
            "inbox-older-page",
            "inbox-past-end",
            "inbox-old-replay",
            "duplicate-sync-failure",
        ]
        .into_iter()
        .map(|name| ("cli_tests::inbox_pages_preserve_replay_history", name)),
    )
    .chain(
        [
            "ordinary-editor-from",
            "tracked-app-from",
            "ordinary-app-from",
            "tracked-null-from",
            "untitled-still-accepted",
            "tracked-editor-from",
            "receive-from",
            "ordinary-thread",
            "app-thread",
            "thread-needs-from",
            "receive-thread",
            "receive-id",
            "receive-text",
            "null-saved-thread",
            "invalid-saved-thread",
            "untitled-saved-thread",
            "saved-inbox-from",
            "legacy-record",
            "invalid-saved-from",
            "editor-saved-from",
        ]
        .into_iter()
        .map(|name| ("cli_tests::titled_send_and_receive", name)),
    )
    .chain(
        ["offset-decimal", "offset-nondigits", "offset-overflow"]
            .into_iter()
            .map(|name| ("cli_tests::parses_decimal_offsets", name)),
    )
    .chain(
        [
            "pair-unreachable-error",
            "pair-unreachable-no-state",
            "pair-http-origin",
            "pair-control-label",
            "pair-format-label",
            "pair-long-label",
            "pair-existing-state",
        ]
        .into_iter()
        .map(|name| ("cli_tests::pair_command_refusals", name)),
    )
    .chain(
        ["provision-check", "provision-check-shape"]
            .into_iter()
            .map(|name| ("cli_tests::provision_reports_approval_check", name)),
    )
    .chain(
        [
            "pair-files",
            "pair-editor-role",
            "pair-status",
            "pair-state-keys",
            "pair-no-ephemeral",
            "pair-loads",
        ]
        .into_iter()
        .map(|name| ("cli_tests::pair_command_writes_only_editor_state", name)),
    )
    .chain(
        ["late-number-error", "late-number-no-state"]
            .into_iter()
            .map(|name| ("cli_tests::pair_command_late_number_leaves_no_state", name)),
    )
    .chain(
        ["lost-final-error", "lost-final-no-state"]
            .into_iter()
            .map(|name| {
                (
                    "cli_tests::pair_command_lost_final_message_removes_state",
                    name,
                )
            }),
    ) {
        let output = Command::new(env::current_exe().unwrap())
            .args(["--exact", test, "--nocapture"])
            .env("STRAPS_CLI_INVERT", name)
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert!(
            !output.status.success(),
            "counterfactual did not fail: {name}"
        );
        assert!(
            String::from_utf8_lossy(&output.stderr).contains(name),
            "wrong counterfactual failed: {name}"
        );
    }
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
        state
            .as_object()
            .unwrap()
            .keys()
            .all(|k| matches!(k.as_str(), "pairing" | "reservations" | "pending" | "inbox")),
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
