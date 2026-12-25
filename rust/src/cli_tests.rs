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
    latest: Vec<(String, String)>,
    latest_status: VecDeque<Result<u16>>,
    latest_saved: Vec<u64>,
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
            latest: vec![],
            latest_status: VecDeque::new(),
            latest_saved: vec![],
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
        let head = self.heads.front().unwrap();
        let stale = state.stale_seq_last.as_deref() == Some(head.id.as_str());
        self.committed_before_ack &= stale || state.inbox.iter().any(|m| m.id == head.id);
        if self.fail_ack {
            return Err("test ack failure".into());
        }
        self.heads.pop_front();
        Ok(())
    }
    fn put_latest(&mut self, id: &str, envelope: &str) -> Result<u16> {
        let state: State = serde_json::from_slice(&fs::read(self.store.join("state.json"))?)?;
        self.latest_saved.push(state.reservations);
        self.latest.push((id.into(), envelope.into()));
        self.latest_status.pop_front().unwrap_or(Ok(204))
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
        seq: None,
        sent_at: None,
    };
    reserve(&store, &mut state, &payload, 0).unwrap();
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
        reserve(&store, &mut state, &payload, 0).is_err(),
    );
    state.reservations = 0;
    let oversized = Payload {
        text: "\0".repeat(8192),
        reply_to: None,
        from: None,
        thread_id: None,
        seq: None,
        sent_at: None,
    };
    check(
        "encode-failure",
        reserve(&store, &mut state, &oversized, 0).is_err(),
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
        reply(&store, &mut state, payload.reply_to.as_deref().unwrap()).unwrap()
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
        seq: None,
        sent_at: None,
    };
    reserve(&store, &mut state, &payload, 0).unwrap();
    let old = serde_json::to_value(&state.pending).unwrap();
    let index = reserve(&store, &mut state, &payload, 0).unwrap();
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
        seq: None,
        sent_at: None,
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
        reply(&store, &mut state, &"c".repeat(32)).unwrap()["id"] == format!("{:032x}", 0),
    );
    check(
        "reply-no-match",
        reply(&store, &mut state, &format!("{:032x}", 0))
            .unwrap()
            .is_null(),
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
        ["wait-ready", "wait-empty", "wait-errors"]
            .into_iter()
            .map(|name| ("cli_tests::maps_wait_statuses", name)),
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
    )
    .chain(
        [
            "session-editor-refused",
            "session-seq-input-refused",
            "session-seq",
            "session-sent-at",
            "session-pending-refused",
            "session-seq-increases",
        ]
        .into_iter()
        .map(|name| ("cli_tests::session_send_assigns_sequence", name)),
    )
    .chain(
        [
            "seq-accepted",
            "seq-stale-dropped",
            "seq-stale-before-ack",
            "seq-stale-ack-failure",
            "seq-stale-counted-once",
            "seq-repost-uncounted",
            "seq-stale-reported",
            "seq-stale-reset",
        ]
        .into_iter()
        .map(|name| ("cli_tests::receive_drops_repeated_sequences", name)),
    )
    .chain(
        [
            "sync-deliver",
            "sync-undeliverable",
            "sync-record-shape",
            "sync-states-saved",
            "sync-once",
            "sync-waiting-kept",
            "reply-answers",
            "reply-repeat",
            "reply-stale-answer",
            "sync-skips-answered",
            "reply-skips-delivered",
            "reply-reported",
            "sync-no-change-no-write",
            "sync-closed-thread",
        ]
        .into_iter()
        .map(|name| ("cli_tests::sync_hands_out_records_once", name)),
    )
    .chain(
        [
            "route-first-owner",
            "route-owner-delivers",
            "route-cut-list",
            "route-dedupe-before-cap",
            "route-cut-undeliverable",
            "route-dead-instance",
        ]
        .into_iter()
        .map(|name| ("cli_tests::sync_routes_by_instance", name)),
    )
    .chain(
        ["page-first", "page-second", "page-skip-no-more"]
            .into_iter()
            .map(|name| ("cli_tests::sync_pages_records", name)),
    )
    .chain(
        [
            "register-pid-zero",
            "register-pid-negative",
            "register-leave-sessions",
            "register-duplicate-thread",
            "register-unknown-member",
            "register-refusal-no-state",
            "register-title-clean",
            "register-quoted-titles-fit",
            "register-long-titles-cut",
            "register-empty-kept",
            "register-leave",
            "register-seventeenth",
            "register-unreadable-stat-kept",
            "register-start-mismatch-pruned",
            "register-start-recorded",
            "register-new-pid-keeps-position",
            "register-same-process-replaced",
            "register-unknown-start-not-replaced",
            "register-replaced-at-limit",
            "register-app-refused",
        ]
        .into_iter()
        .map(|name| ("cli_tests::sync_registration", name)),
    )
    .chain(
        [
            "start-plain",
            "start-spaces-parens",
            "start-short",
            "start-no-paren",
        ]
        .into_iter()
        .map(|name| ("cli_tests::parses_process_start_time", name)),
    )
    .chain(
        [
            "slot-sent",
            "slot-reserved-before-put",
            "slot-same-millisecond-unchanged",
            "slot-pending-untouched",
            "slot-unchanged",
            "slot-resend",
            "slot-ahead-resend",
            "slot-failed",
            "slot-failed-delivers",
            "slot-failed-state",
            "slot-retrying",
            "slot-backoff-doubles",
            "slot-backoff-cap",
            "slot-retry-at-cap-waits",
            "slot-retry-past-cap-expired",
            "slot-retry-ahead-expired",
            "slot-unsupported",
            "slot-unsupported-skip",
            "slot-unsupported-expires",
            "slot-unsupported-404",
            "slot-unsupported-ahead-expired",
            "slot-reservations-exhausted",
            "slot-leave-output",
        ]
        .into_iter()
        .map(|name| ("cli_tests::sync_writes_slot_with_backoff", name)),
    )
    .chain(
        [
            "input-bad-instance",
            "input-sixty-five-sessions",
            "input-bad-thread",
            "input-sixty-five-waiting",
            "input-sixty-four-waiting",
            "input-leave-waiting",
            "input-bad-waiting",
            "input-pid-above-i32",
            "input-del-title-cleaned",
            "start-updated-on-new-pid",
            "start-kept-unreadable",
            "leave-unknown-id-ignored",
            "clock-boundary-delivered",
            "clock-before-unlisted",
            "start-recorded-before-pid-change",
        ]
        .into_iter()
        .map(|name| ("cli_tests::sync_input_rules_and_boundaries", name)),
    )
    .chain(
        ["slot-encode-failed"]
            .into_iter()
            .map(|name| ("cli_tests::slot_encode_error_fails_slot", name)),
    )
    .chain(
        ["slot-saved-before-error"]
            .into_iter()
            .map(|name| ("cli_tests::slot_write_survives_later_error", name)),
    )
    .chain(
        ["counter-reset-saved", "counter-reset-next-zero"]
            .into_iter()
            .map(|name| ("cli_tests::sync_saves_counter_reset", name)),
    )
    .chain(
        ["seq-replay-after-prune"]
            .into_iter()
            .map(|name| ("cli_tests::replay_after_prune_is_dropped", name)),
    )
    .chain(
        ["reply-v1-repeatable", "print-v4-shape"]
            .into_iter()
            .map(|name| ("cli_tests::v1_reply_and_v4_print_shape", name)),
    )
    .chain(
        [
            "prune-count-oldest-delivered",
            "prune-count-new-last",
            "prune-new-reported",
            "prune-count-answered-reported",
        ]
        .into_iter()
        .map(|name| ("cli_tests::prunes_at_count_bound", name)),
    )
    .chain(
        ["prune-size-v1-first"]
            .into_iter()
            .map(|name| ("cli_tests::prunes_at_size_bound", name)),
    )
    .chain(
        ["prune-size-two-heads"]
            .into_iter()
            .map(|name| ("cli_tests::prunes_two_heads_in_one_receive", name)),
    )
    .chain(
        ["prune-size-exact-fit"]
            .into_iter()
            .map(|name| ("cli_tests::size_bound_exact_fit_keeps_records", name)),
    )
    .chain(
        ["prune-size-delivered-entry"]
            .into_iter()
            .map(|name| ("cli_tests::prunes_delivered_at_size_bound", name)),
    )
    .chain(
        ["prune-pending-ignored"]
            .into_iter()
            .map(|name| ("cli_tests::pending_does_not_prune_inbox", name)),
    )
    .chain(
        [
            "load-no-new-fields",
            "load-orphan-delivery",
            "load-missing-delivery",
            "load-app-seq-bound",
            "load-instance-bound",
            "load-session-bound",
            "load-app-seq-app",
            "load-app-stale-last",
            "load-app-instances",
            "load-app-retry",
            "load-app-deliveries",
            "load-app-stale",
            "load-app-pruned",
            "load-app-digest",
            "load-app-sent",
            "load-app-unsupported",
            "load-app-failures",
            "load-instance-bad-id",
            "load-instance-pid-zero",
            "load-instance-bad-title",
            "load-instance-repeat-thread",
            "load-stale-last-format",
            "load-digest-format",
            "load-delivery-sent-at",
            "load-null-digest",
            "load-null-stale-last",
            "load-null-start",
            "load-duplicate-instance",
            "load-instance-bad-thread",
            "load-delivery-key-mismatch",
            "load-bounds-accepted",
        ]
        .into_iter()
        .map(|name| ("cli_tests::load_checks_session_state", name)),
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

const HOUR: u64 = 60 * 60 * 1000;
const NOW: u64 = 1_800_000_000_000;

fn thread(n: u32) -> String {
    format!("{n:032x}")
}

fn instance(n: u32) -> String {
    format!("{:032x}", 0xabc000 + n)
}

fn own_pid() -> i64 {
    i64::from(std::process::id())
}

fn no_stat(_: i32) -> Option<String> {
    None
}

struct Editor {
    _temp: Temp,
    store: Store,
    state: State,
    app: Pairing,
    fake: Fake,
}

fn editor() -> Editor {
    let temp = Temp::new();
    let store = Store::open(&temp.0).unwrap();
    let (editor, app) = pairings();
    store.init(editor).unwrap();
    let state = store.load().unwrap();
    let fake = Fake::new(&store);
    Editor {
        _temp: temp,
        store,
        state,
        app,
        fake,
    }
}

fn session_payload(
    text: &str,
    thread_id: &str,
    seq: u64,
    sent_at: u64,
    reply_to: Option<&str>,
) -> Payload {
    Payload {
        text: text.into(),
        reply_to: reply_to.map(Into::into),
        from: None,
        thread_id: Some(thread_id.into()),
        seq: Some(seq),
        sent_at: Some(sent_at),
    }
}

impl Editor {
    fn head(&self, id: &str, payload: &Payload) -> Head {
        Head {
            id: id.into(),
            ack: "c".repeat(32),
            envelope: encode(
                &key_from_hex(&self.app.send.key).unwrap(),
                &self.app.context(id, true),
                payload,
            )
            .unwrap(),
        }
    }

    fn push(&mut self, id: &str, payload: &Payload) {
        let head = self.head(id, payload);
        self.fake.heads.push_back(head);
    }

    fn receive(&mut self) -> serde_json::Value {
        receive(&self.store, &mut self.state, &mut self.fake).unwrap()
    }

    fn sync_with(
        &mut self,
        input: serde_json::Value,
        now: u64,
        stat: &dyn Fn(i32) -> Option<String>,
    ) -> Result<serde_json::Value> {
        let bytes = serde_json::to_vec(&input).unwrap();
        let result = sync(
            &self.store,
            &mut self.state,
            &mut self.fake,
            &bytes,
            now,
            stat,
        );
        self.state = self.store.load().unwrap();
        result
    }

    fn sync(
        &mut self,
        id: &str,
        threads: &[String],
        waiting: &[String],
        now: u64,
    ) -> serde_json::Value {
        let sessions: Vec<_> = threads
            .iter()
            .map(|t| serde_json::json!({"thread_id":t,"title":"title"}))
            .collect();
        self.sync_with(
            serde_json::json!({"instance":id,"pid":own_pid(),"sessions":sessions,"waiting":waiting}),
            now,
            &no_stat,
        )
        .unwrap()
    }

    fn roster(&self) -> Roster {
        let (id, envelope) = self.fake.latest.last().unwrap();
        straps_message_client::decode_roster(
            &key_from_hex(&self.app.receive.key).unwrap(),
            &self.app.context(id, false),
            envelope,
        )
        .unwrap()
    }

    fn delivery_state(&self, id: &str) -> Option<DeliveryState> {
        self.state.deliveries.get(id).map(|delivery| delivery.state)
    }
}

fn ids(value: &serde_json::Value, key: &str) -> Vec<String> {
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

#[test]
fn session_send_assigns_sequence() {
    let temp = Temp::new();
    let store = Store::open(&temp.0).unwrap();
    let (editor, app) = pairings();
    let bytes = format!(r#"{{"text":"hi","thread_id":"{}"}}"#, thread(1));
    check(
        "session-editor-refused",
        send_input(bytes.as_bytes(), "send", &editor).is_err(),
    );
    check(
        "session-seq-input-refused",
        send_input(
            format!(r#"{{"text":"hi","thread_id":"{}","seq":1}}"#, thread(1)).as_bytes(),
            "send",
            &app,
        )
        .is_err(),
    );
    let payload = send_input(bytes.as_bytes(), "send", &app).unwrap();
    store.init(app.clone()).unwrap();
    let mut state = store.load().unwrap();
    state.reservations = 6;
    let index = reserve(&store, &mut state, &payload, NOW).unwrap();
    let sent = decode(
        &key_from_hex(&editor.receive.key).unwrap(),
        &editor.context(&state.pending[index].id, false),
        &state.pending[index].envelope,
    )
    .unwrap();
    check(
        "session-seq",
        sent.seq == Some(7) && store.load().unwrap().reservations == 7,
    );
    check("session-sent-at", sent.sent_at == Some(NOW));
    check(
        "session-pending-refused",
        reserve(&store, &mut state, &payload, NOW).is_err(),
    );
    let mut fake = Fake::new(&store);
    retry(&store, &mut state, &mut fake).unwrap();
    let index = reserve(&store, &mut state, &payload, NOW + 1).unwrap();
    let next = decode(
        &key_from_hex(&editor.receive.key).unwrap(),
        &editor.context(&state.pending[index].id, false),
        &state.pending[index].envelope,
    )
    .unwrap();
    check(
        "session-seq-increases",
        next.seq == Some(8) && next.sent_at == Some(NOW + 1),
    );
}

#[test]
fn receive_drops_repeated_sequences() {
    let mut e = editor();
    let t = thread(1);
    e.push(&thread(0x101), &session_payload("one", &t, 5, NOW, None));
    e.receive();
    check(
        "seq-accepted",
        e.state.app_seq == 5 && e.delivery_state(&thread(0x101)) == Some(DeliveryState::New),
    );
    e.push(&thread(0x102), &session_payload("same", &t, 5, NOW, None));
    e.push(&thread(0x103), &session_payload("lower", &t, 3, NOW, None));
    e.receive();
    check(
        "seq-stale-dropped",
        e.state.inbox.len() == 1 && e.fake.heads.is_empty() && e.state.stale_seq == 2,
    );
    check("seq-stale-before-ack", e.fake.committed_before_ack);
    e.push(&thread(0x104), &session_payload("again", &t, 4, NOW, None));
    e.fake.fail_ack = true;
    check(
        "seq-stale-ack-failure",
        receive(&e.store, &mut e.state, &mut e.fake).is_err(),
    );
    e.fake.fail_ack = false;
    e.receive();
    check("seq-stale-counted-once", e.state.stale_seq == 3);
    e.push(&thread(0x101), &session_payload("one", &t, 5, NOW, None));
    e.receive();
    check(
        "seq-repost-uncounted",
        e.state.stale_seq == 3 && e.state.inbox.len() == 1,
    );
    let report = e.sync(&instance(1), &[], &[], NOW);
    check("seq-stale-reported", report["stale_seq"] == 3);
    let report = e.sync(&instance(1), &[], &[], NOW);
    check("seq-stale-reset", report["stale_seq"] == 0);
}

#[test]
fn sync_hands_out_records_once() {
    let mut e = editor();
    let (t1, t2) = (thread(1), thread(2));
    e.sync(&instance(1), std::slice::from_ref(&t1), &[], NOW);
    e.push(&thread(0x201), &session_payload("first", &t1, 1, NOW, None));
    e.push(
        &thread(0x202),
        &session_payload("answer", &t1, 2, NOW, Some(&thread(0x900))),
    );
    e.push(
        &thread(0x203),
        &session_payload("late", &t1, 3, NOW - 25 * HOUR, None),
    );
    e.push(
        &thread(0x204),
        &session_payload("early", &t1, 4, NOW + 25 * HOUR, None),
    );
    e.push(
        &thread(0x205),
        &session_payload("unlisted", &t2, 5, NOW, None),
    );
    e.push(
        &thread(0x206),
        &session_payload(
            "stale answer",
            &t1,
            6,
            NOW - 25 * HOUR,
            Some(&thread(0x901)),
        ),
    );
    e.receive();
    let waiting = [thread(0x900), thread(0x901)];
    let first = e.sync(&instance(1), std::slice::from_ref(&t1), &waiting, NOW);
    check("sync-deliver", ids(&first, "deliver") == [thread(0x201)]);
    check(
        "sync-undeliverable",
        ids(&first, "undeliverable") == [thread(0x203), thread(0x204), thread(0x205)]
            && first["undeliverable"][0]["reason"] == "clock"
            && first["undeliverable"][1]["reason"] == "clock"
            && first["undeliverable"][2]["reason"] == "unlisted",
    );
    check(
        "sync-record-shape",
        first["deliver"][0]
            == serde_json::json!({"id":thread(0x201),"text":"first","thread_id":t1}),
    );
    check(
        "sync-states-saved",
        e.delivery_state(&thread(0x201)) == Some(DeliveryState::Delivered)
            && e.delivery_state(&thread(0x203)) == Some(DeliveryState::Reported),
    );
    let second = e.sync(&instance(1), std::slice::from_ref(&t1), &waiting, NOW);
    check(
        "sync-once",
        ids(&second, "deliver").is_empty() && ids(&second, "undeliverable").is_empty(),
    );
    check(
        "sync-waiting-kept",
        e.delivery_state(&thread(0x202)) == Some(DeliveryState::New)
            && e.delivery_state(&thread(0x206)) == Some(DeliveryState::New),
    );
    let answer = reply(&e.store, &mut e.state, &thread(0x900)).unwrap();
    check(
        "reply-answers",
        answer
            == serde_json::json!({"id":thread(0x202),"text":"answer","reply_to":thread(0x900),"thread_id":t1})
            && e.store.load().unwrap().deliveries[&thread(0x202)].state == DeliveryState::Answered,
    );
    check(
        "reply-repeat",
        reply(&e.store, &mut e.state, &thread(0x900)).unwrap() == answer,
    );
    check(
        "reply-stale-answer",
        reply(&e.store, &mut e.state, &thread(0x901)).unwrap()["id"] == thread(0x206),
    );
    e.state = e.store.load().unwrap();
    let after = e.sync(&instance(1), std::slice::from_ref(&t1), &[], NOW);
    check("sync-skips-answered", ids(&after, "deliver").is_empty());
    e.push(
        &thread(0x207),
        &session_payload("same reply", &t1, 7, NOW, Some(&thread(0x902))),
    );
    e.receive();
    e.sync(&instance(1), std::slice::from_ref(&t1), &[], NOW);
    check(
        "reply-skips-delivered",
        reply(&e.store, &mut e.state, &thread(0x902))
            .unwrap()
            .is_null(),
    );
    e.push(
        &thread(0x208),
        &session_payload("reported", &t2, 8, NOW, Some(&thread(0x903))),
    );
    e.receive();
    e.sync(&instance(1), std::slice::from_ref(&t1), &[], NOW);
    check(
        "reply-reported",
        reply(&e.store, &mut e.state, &thread(0x903)).unwrap()["id"] == thread(0x208),
    );
    let before = fs::read(e.store.dir.join("state.json")).unwrap();
    let modified = fs::metadata(e.store.dir.join("state.json"))
        .unwrap()
        .modified()
        .unwrap();
    e.sync(&instance(1), std::slice::from_ref(&t1), &[], NOW + 1);
    check(
        "sync-no-change-no-write",
        fs::read(e.store.dir.join("state.json")).unwrap() == before
            && fs::metadata(e.store.dir.join("state.json"))
                .unwrap()
                .modified()
                .unwrap()
                == modified,
    );
    e.push(
        &thread(0x209),
        &session_payload("closed", &t1, 9, NOW, None),
    );
    e.receive();
    let closed = e.sync(&instance(1), &[], &[], NOW);
    check(
        "sync-closed-thread",
        ids(&closed, "undeliverable") == [thread(0x209)]
            && closed["undeliverable"][0]["reason"] == "unlisted",
    );
}

#[test]
fn sync_routes_by_instance() {
    let mut e = editor();
    let (t1, t2) = (thread(1), thread(2));
    e.sync(&instance(1), &[t1.clone(), t2.clone()], &[], NOW);
    e.sync(&instance(2), std::slice::from_ref(&t1), &[], NOW);
    e.sync(&instance(1), &[t1.clone(), t2.clone()], &[], NOW);
    e.push(
        &thread(0x301),
        &session_payload("shared", &t1, 1, NOW, None),
    );
    e.receive();
    let other = e.sync(&instance(2), std::slice::from_ref(&t1), &[], NOW);
    check(
        "route-first-owner",
        ids(&other, "deliver").is_empty()
            && e.delivery_state(&thread(0x301)) == Some(DeliveryState::New),
    );
    let owner = e.sync(&instance(1), &[t1.clone(), t2.clone()], &[], NOW);
    check(
        "route-owner-delivers",
        ids(&owner, "deliver") == [thread(0x301)],
    );
    let many: Vec<String> = (100..163).map(thread).collect();
    e.sync(&instance(1), &many, &[], NOW);
    let extra = [thread(100), thread(200), thread(201)];
    let report = e.sync(&instance(2), &extra, &[], NOW);
    check(
        "route-cut-list",
        report["cut"] == serde_json::json!([thread(201)]),
    );
    check(
        "route-dedupe-before-cap",
        e.roster().sessions.len() == 64
            && e.roster()
                .sessions
                .iter()
                .any(|s| s.thread_id == thread(200))
            && e.roster()
                .sessions
                .iter()
                .all(|s| s.thread_id != thread(201)),
    );
    e.push(
        &thread(0x302),
        &session_payload("cut", &thread(201), 2, NOW, None),
    );
    e.receive();
    let cut = e.sync(&instance(2), &extra, &[], NOW);
    check(
        "route-cut-undeliverable",
        ids(&cut, "undeliverable") == [thread(0x302)] && cut["undeliverable"][0]["reason"] == "cut",
    );
    e.state.instances[1].pid = dead_pid();
    e.store.save(&e.state).unwrap();
    e.push(
        &thread(0x303),
        &session_payload("dead", &thread(200), 3, NOW, None),
    );
    e.receive();
    let report = e.sync(&instance(1), &many, &[], NOW);
    check(
        "route-dead-instance",
        ids(&report, "undeliverable") == [thread(0x303)] && e.state.instances.len() == 1,
    );
}

#[test]
fn mirror_routes_beyond_roster() {
    let mut e = editor();
    let sessions: Vec<_> = (1..=65)
        .map(|n| serde_json::json!({"thread_id":thread(n),"title":"title"}))
        .collect();
    let question = thread(99);
    let input = serde_json::json!({
        "instance":instance(1),"pid":own_pid(),"mirror":true,
        "sessions":sessions,"waiting":[question]
    });
    let report = e.sync_with(input.clone(), NOW, &no_stat).unwrap();
    check("mirror-cut", report["cut"] == serde_json::json!([thread(65)]));
    let roster = e.roster().sessions;
    check(
        "mirror-roster",
        roster.len() == 64 && roster.iter().all(|s| s.thread_id != thread(65)),
    );
    e.push(
        &thread(101),
        &session_payload("chat", &thread(65), 1, NOW, None),
    );
    e.push(
        &thread(102),
        &session_payload("STRAPS-ANSWER/1 {}", &thread(65), 2, NOW, Some(&question)),
    );
    e.push(
        &thread(103),
        &session_payload("legacy", &thread(65), 3, NOW, Some(&question)),
    );
    e.receive();
    let other = e.sync(&instance(2), &[thread(65)], &[], NOW);
    check(
        "mirror-other",
        ids(&other, "deliver").is_empty() && ids(&other, "undeliverable").is_empty(),
    );
    let owner = e.sync_with(input, NOW, &no_stat).unwrap();
    check(
        "mirror-deliver",
        ids(&owner, "deliver") == [thread(101), thread(102)],
    );
    check(
        "mirror-waiting",
        e.delivery_state(&thread(103)) == Some(DeliveryState::New),
    );
    check(
        "mirror-legacy",
        reply(&e.store, &mut e.state, &question).unwrap()["id"] == thread(103),
    );
}

#[test]
fn mirror_decision_cannot_answer_legacy_question() {
    let mut e = editor();
    let question = thread(99);
    e.push(
        &thread(102),
        &session_payload("STRAPS-ANSWER/1 {}", &thread(65), 1, NOW, Some(&question)),
    );
    e.receive();
    check(
        "mirror-reserved",
        reply(&e.store, &mut e.state, &question).unwrap().is_null(),
    );
    let other = e.sync(&instance(2), &[thread(1)], &[], NOW);
    check(
        "mirror-unlisted",
        other["undeliverable"][0]["reason"] == "unlisted" && ids(&other, "deliver").is_empty(),
    );
}

#[test]
fn mirror_retry_skips_manual_drafts() {
    let mut e = editor();
    let bytes = serde_json::to_vec(&serde_json::json!({
        "text":"STRAPS/1 {}","from":"session","thread_id":thread(2)
    }))
    .unwrap();
    let pairing = &e.state.pairing;
    check(
        "mirror-tracked",
        send_input(&bytes, "send-tracked", pairing).is_err(),
    );
    check(
        "mirror-draft",
        send_input(br#"{"text":"manual"}"#, "send-mirror", pairing).is_err(),
    );
    let event = send_input(&bytes, "send-mirror", pairing).unwrap();
    let draft = send_input(br#"{"text":"manual"}"#, "send-tracked", pairing).unwrap();
    reserve(&e.store, &mut e.state, &draft, NOW).unwrap();
    let manual = e.state.pending[0].id.clone();
    e.fake.fail_put = true;
    for _ in 0..2 {
        let i = reserve(&e.store, &mut e.state, &event, NOW).unwrap();
        let status = send_tracked(&e.store, &mut e.state, &mut e.fake, i).unwrap();
        check("mirror-queued", status["status"] == "queued");
    }
    check("mirror-order", e.fake.puts.len() == 1);
    e.state = e.store.load().unwrap();
    let events: Vec<_> = e.state.pending[1..]
        .iter()
        .map(|p| (p.id.clone(), p.envelope.clone()))
        .collect();
    e.fake.fail_put = false;
    retry_mirror(&e.store, &mut e.state, &mut e.fake).unwrap();
    check("mirror-retry", e.fake.puts[1..] == events);
    let pending = e.store.load().unwrap().pending;
    check(
        "mirror-isolated",
        pending.len() == 1 && pending[0].id == manual,
    );
    let i = reserve(&e.store, &mut e.state, &event, NOW).unwrap();
    let status = send_tracked(&e.store, &mut e.state, &mut e.fake, i).unwrap();
    check(
        "mirror-sent",
        status["status"] == "sent" && status["id"] == e.fake.puts[3].0,
    );
}
fn dead_pid() -> i32 {
    let mut child = Command::new("true").spawn().unwrap();
    let pid = child.id() as i32;
    child.wait().unwrap();
    pid
}

#[test]
fn sync_pages_records() {
    let mut e = editor();
    let t = thread(1);
    e.sync(&instance(1), std::slice::from_ref(&t), &[], NOW);
    for n in 0..20 {
        e.push(
            &format!("{:032x}", 0x400 + n),
            &session_payload("x", &t, n + 1, NOW, None),
        );
    }
    e.receive();
    let first = e.sync(&instance(1), std::slice::from_ref(&t), &[], NOW);
    check(
        "page-first",
        ids(&first, "deliver").len() == 16 && first["more"] == true,
    );
    let second = e.sync(&instance(1), std::slice::from_ref(&t), &[], NOW);
    check(
        "page-second",
        ids(&second, "deliver").len() == 4 && second["more"] == false,
    );
    for n in 20..36 {
        e.push(
            &format!("{:032x}", 0x400 + n),
            &session_payload("x", &t, n + 1, NOW, None),
        );
    }
    e.push(
        &thread(0x4ff),
        &session_payload("x", &t, 37, NOW, Some(&thread(0x999))),
    );
    e.receive();
    let skipped = e.sync(
        &instance(1),
        std::slice::from_ref(&t),
        &[thread(0x999)],
        NOW,
    );
    check(
        "page-skip-no-more",
        ids(&skipped, "deliver").len() == 16 && skipped["more"] == false,
    );
}

#[test]
fn sync_registration() {
    let mut e = editor();
    let input = |sessions: serde_json::Value, extra: serde_json::Value| {
        let mut value = serde_json::json!({"instance":instance(1),"pid":own_pid(),"sessions":sessions,"waiting":[]});
        value
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        value
    };
    let refused =
        |e: &mut Editor, value: serde_json::Value| e.sync_with(value, NOW, &no_stat).is_err();
    let refused_with = |e: &mut Editor, value: serde_json::Value, message: &str| {
        e.sync_with(value, NOW, &no_stat)
            .is_err_and(|error| error.to_string() == message)
    };
    check(
        "register-pid-zero",
        refused(
            &mut e,
            input(serde_json::json!([]), serde_json::json!({"pid":0})),
        ),
    );
    check(
        "register-pid-negative",
        refused(
            &mut e,
            input(serde_json::json!([]), serde_json::json!({"pid":-4})),
        ),
    );
    check(
        "register-leave-sessions",
        refused_with(
            &mut e,
            input(
                serde_json::json!([{"thread_id":thread(1),"title":"t"}]),
                serde_json::json!({"leave":true}),
            ),
            "leave requires empty sessions and waiting",
        ),
    );
    check(
        "register-duplicate-thread",
        refused_with(
            &mut e,
            input(
                serde_json::json!([{"thread_id":thread(1),"title":"a"},{"thread_id":thread(1),"title":"b"}]),
                serde_json::json!({}),
            ),
            "sync sessions repeat a thread_id",
        ),
    );
    check(
        "register-unknown-member",
        refused(
            &mut e,
            input(serde_json::json!([]), serde_json::json!({"extra":1})),
        ),
    );
    check(
        "register-refusal-no-state",
        e.state.instances.is_empty() && e.fake.latest.is_empty(),
    );
    e.sync_with(
        input(serde_json::json!([{"thread_id":thread(1),"title":"line\nbreak"}, {"thread_id":thread(2),"title":"\u{1}"}]), serde_json::json!({})),
        NOW,
        &no_stat,
    )
    .unwrap();
    check(
        "register-title-clean",
        e.roster().sessions
            == vec![
                RosterSession {
                    thread_id: thread(1),
                    from: "line break".into(),
                },
                RosterSession {
                    thread_id: thread(2),
                    from: "Untitled".into(),
                },
            ],
    );
    let quoted: Vec<_> = (0..64)
        .map(|n| serde_json::json!({"thread_id":thread(n),"title":"\"".repeat(256)}))
        .collect();
    let sent = e
        .sync_with(
            input(serde_json::Value::Array(quoted), serde_json::json!({})),
            NOW,
            &no_stat,
        )
        .unwrap();
    check(
        "register-quoted-titles-fit",
        sent["slot"] == "sent" && e.roster().sessions.len() == 64,
    );
    let long: Vec<_> = (0..64)
        .map(|n| serde_json::json!({"thread_id":thread(n),"title":"€".repeat(4096)}))
        .collect();
    let long_sent = e
        .sync_with(
            input(serde_json::Value::Array(long), serde_json::json!({})),
            NOW,
            &no_stat,
        )
        .unwrap();
    check(
        "register-long-titles-cut",
        long_sent["slot"] == "sent"
            && e.roster()
                .sessions
                .iter()
                .all(|s| s.from.len() == 255 && s.from.chars().all(|c| c == '€')),
    );
    e.sync(&instance(1), &[], &[], NOW);
    check(
        "register-empty-kept",
        e.state.instances.len() == 1 && e.state.instances[0].sessions.is_empty(),
    );
    e.sync_with(serde_json::json!({"instance":instance(1),"pid":own_pid(),"sessions":[],"waiting":[],"leave":true}), NOW, &no_stat)
        .unwrap();
    check("register-leave", e.state.instances.is_empty());
    for n in 0..16 {
        e.sync(&instance(n), &[], &[], NOW);
    }
    check(
        "register-seventeenth",
        e.sync_with(
            serde_json::json!({"instance":instance(16),"pid":own_pid(),"sessions":[],"waiting":[]}),
            NOW,
            &no_stat,
        )
        .is_err_and(|error| error.to_string().contains("16 Neovim instances"))
            && e.state.instances.len() == 16,
    );
    let order: Vec<String> = e.state.instances.iter().map(|i| i.id.clone()).collect();
    e.store.save(&e.state).unwrap();
    e.sync_with(
        serde_json::json!({"instance":instance(2),"pid":1,"sessions":[],"waiting":[]}),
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
    e.store.save(&e.state).unwrap();
    e.sync_with(
        serde_json::json!({"instance":instance(0),"pid":own_pid(),"sessions":[],"waiting":[]}),
        NOW,
        &no_stat,
    )
    .unwrap();
    check(
        "register-unreadable-stat-kept",
        e.state.instances.len() == 16,
    );
    e.sync_with(
        serde_json::json!({"instance":instance(0),"pid":own_pid(),"sessions":[],"waiting":[]}),
        NOW,
        &proc_stat,
    )
    .unwrap();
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
        serde_json::json!({"instance":instance(20),"pid":own_pid(),"sessions":[{"thread_id":thread(1),"title":"t"}],"waiting":[]}),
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
    e.sync_with(
        serde_json::json!({"instance":instance(21),"pid":own_pid(),"sessions":[],"waiting":[]}),
        NOW,
        &no_stat,
    )
    .unwrap();
    check(
        "register-unknown-start-not-replaced",
        e.state.instances.len() == count + 1 && e.state.instances[0].id == instance(20),
    );
    e.sync_with(
        serde_json::json!({"instance":instance(22),"pid":own_pid(),"sessions":[],"waiting":[]}),
        NOW,
        &proc_stat,
    )
    .unwrap();
    check(
        "register-replaced-at-limit",
        e.state.instances.len() == 16 && e.state.instances[0].id == instance(22),
    );
    let mut app = editor();
    app.store.remove_state().unwrap();
    app.store.init(app.app.clone()).unwrap();
    app.state = app.store.load().unwrap();
    check(
        "register-app-refused",
        app.sync_with(
            serde_json::json!({"instance":instance(1),"pid":own_pid(),"sessions":[],"waiting":[]}),
            NOW,
            &no_stat,
        )
        .is_err(),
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
fn sync_slot_sorts_sessions_by_title() {
    let mut e = editor();
    check(
        "order-first-sent",
        e.sync(&instance(1), &[thread(1), thread(2)], &[], NOW)["slot"] == "sent",
    );
    check(
        "order-swap-unchanged",
        e.sync(&instance(1), &[thread(2), thread(1)], &[], NOW + 1000)["slot"] == "unchanged"
            && e.fake.latest.len() == 1,
    );
    check(
        "order-set-change-sent",
        e.sync(&instance(1), &[thread(2), thread(3)], &[], NOW + 2000)["slot"] == "sent",
    );
    e.sync_with(
        serde_json::json!({"instance":instance(1),"pid":own_pid(),"waiting":[],"sessions":[
            {"thread_id":thread(4),"title":"Beta"},
            {"thread_id":thread(8),"title":"Alpha"},
            {"thread_id":thread(7),"title":"alpha"},
            {"thread_id":thread(6),"title":"alpha"},
        ]}),
        NOW + 3000,
        &no_stat,
    )
    .unwrap();
    let order: Vec<(String, String)> = e
        .roster()
        .sessions
        .into_iter()
        .map(|s| (s.from, s.thread_id))
        .collect();
    check(
        "order-by-title",
        order
            == vec![
                ("Alpha".into(), thread(8)),
                ("alpha".into(), thread(6)),
                ("alpha".into(), thread(7)),
                ("Beta".into(), thread(4)),
            ],
    );
}

#[test]
fn sync_writes_slot_with_backoff() {
    let mut e = editor();
    let t = [thread(1)];
    let first = e.sync(&instance(1), &t, &[], NOW);
    check(
        "slot-sent",
        first["slot"] == "sent"
            && e.roster().sessions[0].thread_id == t[0]
            && e.roster().sent_at == NOW,
    );
    check(
        "slot-pending-untouched",
        e.state.pending.is_empty() && e.state.reservations == 1,
    );
    check("slot-reserved-before-put", e.fake.latest_saved == [1]);
    check(
        "slot-same-millisecond-unchanged",
        e.sync(&instance(1), &t, &[], NOW)["slot"] == "unchanged" && e.fake.latest.len() == 1,
    );
    check(
        "slot-unchanged",
        e.sync(&instance(1), &t, &[], NOW + 29 * 60 * 1000)["slot"] == "unchanged",
    );
    check(
        "slot-resend",
        e.sync(&instance(1), &t, &[], NOW + 30 * 60 * 1000)["slot"] == "sent",
    );
    check("slot-ahead-resend", {
        e.state.roster_sent_ms = NOW + HOUR;
        e.store.save(&e.state).unwrap();
        e.sync(&instance(1), &t, &[], NOW + 31 * 60 * 1000)["slot"] == "sent"
    });
    let reservations = e.state.reservations;
    e.fake.latest_status.push_back(Ok(503));
    e.push(&thread(0x501), &session_payload("x", &t[0], 1, NOW, None));
    e.receive();
    let failed = e.sync(&instance(1), &[thread(1), thread(2)], &[], NOW);
    check(
        "slot-failed",
        failed["slot"] == "failed" && failed["slot_error"] == "relay slot write returned 503",
    );
    check(
        "slot-failed-delivers",
        ids(&failed, "deliver") == [thread(0x501)],
    );
    check(
        "slot-failed-state",
        e.state.reservations == reservations + 1
            && e.state.pending.is_empty()
            && e.state.roster_failures == 1
            && e.state.roster_retry_ms == NOW + 30_000,
    );
    let puts = e.fake.latest.len();
    let waiting = e.sync(&instance(1), &[thread(1), thread(2)], &[], NOW + 29_000);
    check(
        "slot-retrying",
        waiting["slot"] == "retrying"
            && e.fake.latest.len() == puts
            && e.state.reservations == reservations + 1,
    );
    e.fake.latest_status.push_back(Err("unreachable".into()));
    let again = e.sync(&instance(1), &[thread(1), thread(2)], &[], NOW + 30_000);
    check(
        "slot-backoff-doubles",
        again["slot"] == "failed"
            && again["slot_error"] == "relay slot write failed: unreachable"
            && e.state.roster_retry_ms == NOW + 30_000 + 60_000,
    );
    e.state.roster_failures = u64::MAX - 1;
    e.store.save(&e.state).unwrap();
    e.fake.latest_status.push_back(Ok(500));
    e.sync(&instance(1), &[thread(1), thread(2)], &[], NOW + 90_000);
    check(
        "slot-backoff-cap",
        e.state.roster_retry_ms == NOW + 90_000 + 15 * 60 * 1000,
    );
    let puts = e.fake.latest.len();
    e.state.roster_retry_ms = NOW + 95_000 + 15 * 60 * 1000;
    e.store.save(&e.state).unwrap();
    check(
        "slot-retry-at-cap-waits",
        e.sync(&instance(1), &[thread(1), thread(2)], &[], NOW + 95_000)["slot"] == "retrying"
            && e.fake.latest.len() == puts,
    );
    e.state.roster_retry_ms = NOW + 95_000 + 15 * 60 * 1000 + 1;
    e.store.save(&e.state).unwrap();
    e.fake.latest_status.push_back(Ok(500));
    check(
        "slot-retry-past-cap-expired",
        e.sync(&instance(1), &[thread(1), thread(2)], &[], NOW + 95_000)["slot"] == "failed"
            && e.fake.latest.len() == puts + 1,
    );
    e.state.roster_retry_ms = NOW + 2 * HOUR;
    e.store.save(&e.state).unwrap();
    let ahead = e.sync(&instance(1), &[thread(1), thread(2)], &[], NOW + 100_000);
    check(
        "slot-retry-ahead-expired",
        ahead["slot"] == "sent" && e.state.roster_failures == 0 && e.state.roster_retry_ms == 0,
    );
    e.state.roster_failures = 3;
    e.state.roster_retry_ms = NOW + HOUR - 1;
    e.store.save(&e.state).unwrap();
    e.fake.latest_status.push_back(Ok(405));
    let unsupported = e.sync(&instance(1), &[thread(3)], &[], NOW + HOUR);
    check(
        "slot-unsupported",
        unsupported["slot"] == "unsupported"
            && e.state.roster_unsupported_ms == NOW + HOUR
            && e.state.roster_failures == 0
            && e.state.roster_retry_ms == 0,
    );
    let reservations = e.state.reservations;
    let skipped = e.sync(&instance(1), &[thread(4)], &[], NOW + 2 * HOUR - 1);
    check(
        "slot-unsupported-skip",
        skipped["slot"] == "unsupported" && e.state.reservations == reservations,
    );
    let written = e.sync(&instance(1), &[thread(4)], &[], NOW + 2 * HOUR);
    check(
        "slot-unsupported-expires",
        written["slot"] == "sent" && e.state.roster_unsupported_ms == 0,
    );
    e.state.roster_failures = 3;
    e.state.roster_retry_ms = NOW + 3 * HOUR - 1;
    e.store.save(&e.state).unwrap();
    e.fake.latest_status.push_back(Ok(404));
    let missing = e.sync(&instance(1), &[thread(5)], &[], NOW + 3 * HOUR);
    check(
        "slot-unsupported-404",
        missing["slot"] == "unsupported"
            && e.state.roster_unsupported_ms == NOW + 3 * HOUR
            && e.state.roster_failures == 0
            && e.state.roster_retry_ms == 0,
    );
    e.state.roster_unsupported_ms = NOW + 10 * HOUR;
    e.store.save(&e.state).unwrap();
    check(
        "slot-unsupported-ahead-expired",
        e.sync(&instance(1), &[thread(6)], &[], NOW + 3 * HOUR)["slot"] == "sent",
    );
    e.state.reservations = LIMIT;
    e.store.save(&e.state).unwrap();
    e.push(
        &thread(0x502),
        &session_payload("x", &thread(6), 2, NOW + 3 * HOUR, None),
    );
    e.receive();
    let exhausted = e.sync(&instance(1), &[thread(6), thread(7)], &[], NOW + 3 * HOUR);
    check(
        "slot-reservations-exhausted",
        exhausted["slot"] == "failed"
            && exhausted["slot_error"] == "send reservations exhausted"
            && ids(&exhausted, "deliver") == [thread(0x502)],
    );
    let left = e
        .sync_with(serde_json::json!({"instance":instance(1),"pid":own_pid(),"sessions":[],"waiting":[],"leave":true}), NOW + 3 * HOUR, &no_stat)
        .unwrap();
    check(
        "slot-leave-output",
        left.get("deliver").is_none()
            && left["cut"] == serde_json::json!([])
            && left["slot"].is_string(),
    );
}

fn bulk_state(
    e: &mut Editor,
    count: usize,
    text: &str,
    state_of: impl Fn(usize) -> Option<DeliveryState>,
) {
    for n in 0..count {
        let id = format!("{:032x}", 0x10000 + n);
        let thread_id = state_of(n).map(|_| thread(1));
        e.state.inbox.push(Message {
            id: id.clone(),
            text: text.into(),
            reply_to: None,
            from: None,
            thread_id,
        });
        if let Some(state) = state_of(n) {
            e.state.deliveries.insert(
                id,
                Delivery {
                    sent_at: NOW,
                    state,
                },
            );
        }
    }
    e.state.app_seq = count as u64;
    e.store.save(&e.state).unwrap();
}

#[test]
fn sync_saves_counter_reset() {
    let mut e = editor();
    e.sync(&instance(1), &[thread(1)], &[], NOW);
    e.state.pruned_new = 2;
    e.state.stale_seq = 3;
    e.state.stale_seq_last = Some(thread(9));
    e.store.save(&e.state).unwrap();
    let report = e.sync(&instance(1), &[thread(1)], &[], NOW);
    check(
        "counter-reset-saved",
        report["slot"] == "unchanged"
            && report["pruned_new"] == 2
            && report["stale_seq"] == 3
            && e.store.load().unwrap().pruned_new == 0
            && e.store.load().unwrap().stale_seq == 0,
    );
    let next = e.sync(&instance(1), &[thread(1)], &[], NOW);
    check(
        "counter-reset-next-zero",
        next["pruned_new"] == 0 && next["stale_seq"] == 0,
    );
}

#[test]
fn replay_after_prune_is_dropped() {
    let mut e = editor();
    e.push(
        &thread(0x111),
        &session_payload("one", &thread(1), 5, NOW, None),
    );
    e.receive();
    e.state.inbox.clear();
    e.state.deliveries.clear();
    e.store.save(&e.state).unwrap();
    e.push(
        &thread(0x111),
        &session_payload("one", &thread(1), 5, NOW, None),
    );
    e.receive();
    check(
        "seq-replay-after-prune",
        e.state.inbox.is_empty() && e.fake.heads.is_empty() && e.state.stale_seq == 1,
    );
}

#[test]
fn v1_reply_and_v4_print_shape() {
    let mut e = editor();
    let question = thread(0x900);
    e.push(
        &thread(0x121),
        &Payload {
            text: "yes".into(),
            reply_to: Some(question.clone()),
            from: None,
            thread_id: None,
            seq: None,
            sent_at: None,
        },
    );
    e.push(
        &thread(0x122),
        &session_payload("hi", &thread(1), 1, NOW, None),
    );
    let received = e.receive();
    let first = reply(&e.store, &mut e.state, &question).unwrap();
    let second = reply(&e.store, &mut e.state, &question).unwrap();
    let page = inbox_page(&e.state, 0).unwrap();
    check(
        "reply-v1-repeatable",
        first["id"] == thread(0x121)
            && first == second
            && page.as_array().unwrap().contains(&first),
    );
    let keys = |value: &serde_json::Value| {
        value
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["id"] == thread(0x122))
            .unwrap()
            .as_object()
            .unwrap()
            .keys()
            .cloned()
            .collect::<Vec<_>>()
    };
    check(
        "print-v4-shape",
        keys(&received) == ["id", "text", "thread_id"]
            && keys(&page) == ["id", "text", "thread_id"],
    );
}

#[test]
fn sync_input_rules_and_boundaries() {
    let mut e = editor();
    let base = |extra: serde_json::Value| {
        let mut value =
            serde_json::json!({"instance":instance(1),"pid":own_pid(),"sessions":[],"waiting":[]});
        value
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        value
    };
    let refused = |e: &mut Editor, value: serde_json::Value, message: &str| {
        e.sync_with(value, NOW, &no_stat)
            .is_err_and(|error| error.to_string() == message)
            && e.store.load().is_ok()
            && e.state.instances.is_empty()
    };
    let sessions = |count: u32| -> serde_json::Value {
        (0..count)
            .map(|n| serde_json::json!({"thread_id":thread(n),"title":"t"}))
            .collect()
    };
    let waiting = |count: u32| -> serde_json::Value { (0..count).map(thread).collect() };
    check(
        "input-bad-instance",
        refused(
            &mut e,
            base(serde_json::json!({"instance":"ABC"})),
            "sync instance must be 32 lowercase hexadecimal characters",
        ),
    );
    check(
        "input-sixty-five-sessions",
        refused(
            &mut e,
            base(serde_json::json!({"sessions":sessions(65)})),
            "sync accepts at most 64 sessions and 64 waiting IDs",
        ),
    );
    check(
        "input-bad-thread",
        refused(
            &mut e,
            base(serde_json::json!({"sessions":[{"thread_id":"A".repeat(32),"title":"t"}]})),
            "sync thread_id must be 32 lowercase hexadecimal characters",
        ),
    );
    check(
        "input-sixty-five-waiting",
        refused(
            &mut e,
            base(serde_json::json!({"waiting":waiting(65)})),
            "sync accepts at most 64 sessions and 64 waiting IDs",
        ),
    );
    check(
        "input-leave-waiting",
        refused(
            &mut e,
            base(serde_json::json!({"leave":true,"waiting":[thread(1)]})),
            "leave requires empty sessions and waiting",
        ),
    );
    check(
        "input-bad-waiting",
        refused(
            &mut e,
            base(serde_json::json!({"waiting":["x"]})),
            "sync waiting IDs must be 32 lowercase hexadecimal characters",
        ),
    );
    check(
        "input-pid-above-i32",
        refused(
            &mut e,
            base(serde_json::json!({"pid":4294967297u64})),
            "sync pid must be between 1 and 2147483647",
        ),
    );
    let deleted = e
        .sync_with(
            base(serde_json::json!({"sessions":[{"thread_id":thread(1),"title":"a\u{7f}b"}]})),
            NOW,
            &no_stat,
        )
        .unwrap();
    check(
        "input-del-title-cleaned",
        deleted["slot"] == "sent" && e.roster().sessions[0].from == "a b",
    );
    e.sync_with(base(serde_json::json!({"leave":true})), NOW, &no_stat)
        .unwrap();
    check(
        "input-sixty-four-waiting",
        e.sync_with(
            base(serde_json::json!({"waiting":waiting(64)})),
            NOW,
            &no_stat,
        )
        .is_ok(),
    );
    let own_start = proc_stat(own_pid() as i32).as_deref().and_then(start_time);
    let init_start = proc_stat(1).as_deref().and_then(start_time);
    e.sync_with(base(serde_json::json!({})), NOW, &proc_stat)
        .unwrap();
    check(
        "start-recorded-before-pid-change",
        e.state.instances[0].start == own_start,
    );
    e.sync_with(
        base(serde_json::json!({"instance":instance(1),"pid":1})),
        NOW,
        &proc_stat,
    )
    .unwrap();
    check(
        "start-updated-on-new-pid",
        own_start.is_some()
            && init_start.is_some()
            && own_start != init_start
            && e.state.instances.len() == 1
            && e.state.instances[0].start == init_start,
    );
    e.sync_with(
        base(serde_json::json!({"instance":instance(2)})),
        NOW,
        &proc_stat,
    )
    .unwrap();
    e.sync_with(
        base(serde_json::json!({"instance":instance(2)})),
        NOW,
        &no_stat,
    )
    .unwrap();
    check(
        "start-kept-unreadable",
        e.state.instances[1].id == instance(2) && e.state.instances[1].start == own_start,
    );
    e.sync_with(
        base(serde_json::json!({"instance":instance(99),"leave":true})),
        NOW,
        &proc_stat,
    )
    .unwrap();
    check(
        "leave-unknown-id-ignored",
        e.state.instances.len() == 2 && e.state.instances[1].id == instance(2),
    );
    let mut d = editor();
    d.sync(&instance(1), &[thread(1)], &[], NOW);
    d.push(
        &thread(0x131),
        &session_payload("edge", &thread(1), 1, NOW - 24 * HOUR, None),
    );
    d.push(
        &thread(0x132),
        &session_payload("both", &thread(7), 2, NOW - 25 * HOUR, None),
    );
    d.receive();
    let report = d.sync(&instance(1), &[thread(1)], &[], NOW);
    check(
        "clock-boundary-delivered",
        ids(&report, "deliver") == [thread(0x131)],
    );
    check(
        "clock-before-unlisted",
        ids(&report, "undeliverable") == [thread(0x132)]
            && report["undeliverable"][0]["reason"] == "clock",
    );
}

#[test]
fn slot_encode_error_fails_slot() {
    let mut e = editor();
    let late = MAX_SENT_AT + 1;
    let report = e.sync(&instance(1), &[thread(1)], &[], late);
    check(
        "slot-encode-failed",
        report["slot"] == "failed"
            && report["slot_error"]
                .as_str()
                .is_some_and(|error| error.starts_with("slot envelope encoding failed: "))
            && e.fake.latest.is_empty()
            && e.state.reservations == 1
            && e.state.roster_failures == 1
            && e.state.roster_retry_ms == late + 30_000,
    );
}

#[test]
fn slot_write_survives_later_error() {
    let mut e = editor();
    bulk_state(&mut e, 1, &"x".repeat(MAX_TEXT + 1), |_| {
        Some(DeliveryState::New)
    });
    let result = e.sync_with(
        serde_json::json!({"instance":instance(1),"pid":own_pid(),"sessions":[],"waiting":[]}),
        NOW,
        &no_stat,
    );
    check(
        "slot-saved-before-error",
        result.is_err()
            && e.fake.latest.len() == 1
            && e.state.roster_digest.is_some()
            && e.state.roster_sent_ms == NOW,
    );
}

#[test]
fn prunes_at_count_bound() {
    let mut e = editor();
    bulk_state(&mut e, RECORD_LIMIT, "x", |n| match n {
        0 => Some(DeliveryState::New),
        1 => Some(DeliveryState::Delivered),
        _ => Some(DeliveryState::New),
    });
    e.push(
        &thread(0x601),
        &session_payload("new", &thread(1), RECORD_LIMIT as u64 + 1, NOW, None),
    );
    e.receive();
    e.state = e.store.load().unwrap();
    check(
        "prune-count-oldest-delivered",
        e.state.inbox.len() == RECORD_LIMIT
            && e.state.inbox[0].id == format!("{:032x}", 0x10000)
            && e.state.inbox[1].id == format!("{:032x}", 0x10002)
            && !e
                .state
                .deliveries
                .contains_key(&format!("{:032x}", 0x10001))
            && e.state.pruned_new == 0,
    );
    e.push(
        &thread(0x602),
        &session_payload("newer", &thread(1), RECORD_LIMIT as u64 + 2, NOW, None),
    );
    e.receive();
    e.state = e.store.load().unwrap();
    check(
        "prune-count-new-last",
        e.state.inbox.len() == RECORD_LIMIT
            && e.state.inbox[0].id == format!("{:032x}", 0x10002)
            && e.state.pruned_new == 1,
    );
    let report = e.sync(&instance(1), &[], &[], NOW);
    check(
        "prune-new-reported",
        report["pruned_new"] == 1 && e.state.pruned_new == 0,
    );
    for delivery in e.state.deliveries.values_mut() {
        delivery.state = DeliveryState::New;
    }
    for (offset, delivery_state) in [(3, DeliveryState::Answered), (5, DeliveryState::Reported)] {
        let id = format!("{:032x}", 0x10000 + offset);
        e.state.deliveries.get_mut(&id).unwrap().state = delivery_state;
    }
    e.store.save(&e.state).unwrap();
    for n in 0..2u64 {
        e.push(
            &thread(0x603 + n as u32),
            &session_payload("later", &thread(1), RECORD_LIMIT as u64 + 3 + n, NOW, None),
        );
    }
    e.receive();
    e.state = e.store.load().unwrap();
    check(
        "prune-count-answered-reported",
        e.state.inbox.len() == RECORD_LIMIT
            && e.state.inbox[0].id == format!("{:032x}", 0x10002)
            && e.state.inbox[1].id == format!("{:032x}", 0x10004)
            && e.state.inbox[2].id == format!("{:032x}", 0x10006)
            && e.state.pruned_new == 0,
    );
}

#[test]
fn prunes_at_size_bound() {
    let mut e = editor();
    let text = "\0".repeat(8000);
    let incoming = serde_json::to_vec(&Message {
        id: thread(0),
        text: text.clone(),
        reply_to: None,
        from: None,
        thread_id: Some(thread(1)),
    })
    .unwrap()
    .len()
        + 1;
    let count = INBOX_BUDGET / incoming;
    bulk_state(&mut e, count, &text, |n| {
        (n != 1).then_some(DeliveryState::New)
    });
    e.state.inbox[1].text = "\0".repeat(8100);
    e.store.save(&e.state).unwrap();
    e.push(
        &thread(0x701),
        &session_payload(&text, &thread(1), count as u64 + 1, NOW, None),
    );
    e.receive();
    e.state = e.store.load().unwrap();
    check(
        "prune-size-v1-first",
        e.state.inbox.len() == count
            && e.state.inbox[0].id == format!("{:032x}", 0x10000)
            && e.state.inbox[1].id == format!("{:032x}", 0x10002)
            && e.state.inbox.last().unwrap().id == thread(0x701)
            && e.state.pruned_new == 0,
    );
}

fn size_bound_editor() -> (Editor, String, usize, usize) {
    let mut e = editor();
    let text = "\0".repeat(8000);
    let incoming = serde_json::to_vec(&Message {
        id: thread(0),
        text: text.clone(),
        reply_to: None,
        from: None,
        thread_id: Some(thread(1)),
    })
    .unwrap()
    .len()
        + 1;
    let count = INBOX_BUDGET / incoming;
    bulk_state(&mut e, count, &text, |_| Some(DeliveryState::New));
    (e, text, incoming, count)
}

#[test]
fn prunes_two_heads_in_one_receive() {
    let (mut e, text, _, count) = size_bound_editor();
    for n in 1..=2 {
        e.push(
            &thread(0x710 + n as u32),
            &session_payload(&text, &thread(1), count as u64 + n, NOW, None),
        );
    }
    e.receive();
    e.state = e.store.load().unwrap();
    check(
        "prune-size-two-heads",
        e.state.inbox.len() == count
            && e.state.pruned_new == 2
            && e.state.inbox[0].id == format!("{:032x}", 0x10002)
            && e.state.inbox[count - 2..]
                .iter()
                .map(|m| m.id.clone())
                .collect::<Vec<_>>()
                == [thread(0x711), thread(0x712)],
    );
}

#[test]
fn size_bound_exact_fit_keeps_records() {
    let (mut e, text, incoming, count) = size_bound_editor();
    let keep = count - 1;
    e.state.inbox.truncate(keep);
    e.state
        .deliveries
        .retain(|id, _| e.state.inbox.iter().any(|m| &m.id == id));
    let mut spare = INBOX_BUDGET - (keep + 1) * incoming;
    for message in e.state.inbox.iter_mut() {
        let extra = spare.min(MAX_TEXT - 8000);
        message.text.push_str(&"a".repeat(extra));
        spare -= extra;
    }
    e.store.save(&e.state).unwrap();
    e.push(
        &thread(0x720),
        &session_payload(&text, &thread(1), count as u64 + 1, NOW, None),
    );
    e.receive();
    e.state = e.store.load().unwrap();
    check(
        "prune-size-exact-fit",
        spare == 0
            && e.state.inbox.len() == keep + 1
            && inbox_sizes(&e.state).unwrap().iter().sum::<usize>() == INBOX_BUDGET
            && e.state.pruned_new == 0,
    );
}

#[test]
fn prunes_delivered_at_size_bound() {
    let mut e = editor();
    let text = "\0".repeat(8000);
    let incoming = serde_json::to_vec(&Message {
        id: thread(0),
        text: text.clone(),
        reply_to: None,
        from: None,
        thread_id: Some(thread(1)),
    })
    .unwrap()
    .len()
        + 1;
    let count = INBOX_BUDGET / incoming;
    bulk_state(&mut e, count, &text, |n| {
        Some(if n == 1 {
            DeliveryState::Delivered
        } else {
            DeliveryState::New
        })
    });
    e.push(
        &thread(0x702),
        &session_payload(&text, &thread(1), count as u64 + 1, NOW, None),
    );
    e.receive();
    e.state = e.store.load().unwrap();
    let pruned = format!("{:032x}", 0x10001);
    check(
        "prune-size-delivered-entry",
        e.state.inbox.len() == count
            && e.state.inbox.iter().all(|m| m.id != pruned)
            && !e.state.deliveries.contains_key(&pruned)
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
            mirror: false,
        });
    }
    e.store.save(&e.state).unwrap();
    e.push(
        &thread(0x801),
        &session_payload("x", &thread(1), 11, NOW, None),
    );
    e.receive();
    check(
        "prune-pending-ignored",
        e.store.load().unwrap().inbox.len() == 11,
    );
}

#[test]
fn load_checks_session_state() {
    let mut e = editor();
    let saved = serde_json::to_value(&e.state).unwrap();
    check(
        "load-no-new-fields",
        saved
            .as_object()
            .unwrap()
            .keys()
            .all(|k| matches!(k.as_str(), "pairing" | "reservations" | "pending" | "inbox")),
    );
    let rejects = |e: &Editor, change: &dyn Fn(&mut serde_json::Value)| {
        let mut value = serde_json::to_value(&e.state).unwrap();
        change(&mut value);
        fs::write(
            e.store.dir.join("state.json"),
            serde_json::to_vec(&value).unwrap(),
        )
        .unwrap();
        let result = e.store.load().is_err();
        e.store.save(&e.state).unwrap();
        result
    };
    check(
        "load-orphan-delivery",
        rejects(&e, &|v| {
            v["deliveries"] = serde_json::json!({thread(1): {"sent_at": 0, "state": "new"}})
        }),
    );
    check(
        "load-missing-delivery",
        rejects(
            &e,
            &|v| {
                v["inbox"] =
                    serde_json::json!([{"id": thread(1), "text": "x", "thread_id": thread(2)}])
            },
        ),
    );
    check(
        "load-app-seq-bound",
        rejects(&e, &|v| v["app_seq"] = (MAX_SEQ + 1).into()),
    );
    check(
        "load-instance-bound",
        rejects(&e, &|v| {
            v["instances"] = (0..17)
                .map(|n| serde_json::json!({"id": instance(n), "pid": 1, "sessions": []}))
                .collect();
        }),
    );
    check(
        "load-session-bound",
        rejects(&e, &|v| {
            let sessions: Vec<_> = (0..65)
                .map(|n| serde_json::json!({"thread_id": thread(n), "title": "t"}))
                .collect();
            v["instances"] =
                serde_json::json!([{"id": instance(1), "pid": 1, "sessions": sessions}]);
        }),
    );
    for (name, field, value) in [
        (
            "load-instance-bad-id",
            "instances",
            serde_json::json!([{"id": "A".repeat(32), "pid": 1, "sessions": []}]),
        ),
        (
            "load-instance-pid-zero",
            "instances",
            serde_json::json!([{"id": instance(1), "pid": 0, "sessions": []}]),
        ),
        (
            "load-instance-bad-title",
            "instances",
            serde_json::json!([{"id": instance(1), "pid": 1, "sessions": [{"thread_id": thread(1), "title": "a\u{1}"}]}]),
        ),
        (
            "load-instance-repeat-thread",
            "instances",
            serde_json::json!([{"id": instance(1), "pid": 1, "sessions": [{"thread_id": thread(1), "title": "a"}, {"thread_id": thread(1), "title": "b"}]}]),
        ),
        (
            "load-stale-last-format",
            "stale_seq_last",
            serde_json::json!("x"),
        ),
        (
            "load-digest-format",
            "roster_digest",
            serde_json::json!("x"),
        ),
        ("load-null-digest", "roster_digest", serde_json::Value::Null),
        (
            "load-null-stale-last",
            "stale_seq_last",
            serde_json::Value::Null,
        ),
        (
            "load-null-start",
            "instances",
            serde_json::json!([{"id": instance(1), "pid": 1, "start": null, "sessions": []}]),
        ),
        (
            "load-duplicate-instance",
            "instances",
            serde_json::json!([{"id": instance(1), "pid": 1, "sessions": []}, {"id": instance(1), "pid": 2, "sessions": []}]),
        ),
        (
            "load-instance-bad-thread",
            "instances",
            serde_json::json!([{"id": instance(1), "pid": 1, "sessions": [{"thread_id": "A".repeat(32), "title": "t"}]}]),
        ),
    ] {
        check(name, rejects(&e, &|v| v[field] = value.clone()));
    }
    check(
        "load-delivery-key-mismatch",
        rejects(&e, &|v| {
            v["inbox"] =
                serde_json::json!([{"id": thread(1), "text": "x", "thread_id": thread(2)}]);
            v["deliveries"] = serde_json::json!({thread(3): {"sent_at": 0, "state": "new"}});
        }),
    );
    check(
        "load-bounds-accepted",
        !rejects(&e, &|v| {
            v["app_seq"] = MAX_SEQ.into();
            v["inbox"] =
                serde_json::json!([{"id": thread(1), "text": "x", "thread_id": thread(2)}]);
            v["deliveries"] =
                serde_json::json!({thread(1): {"sent_at": MAX_SENT_AT, "state": "new"}});
        }),
    );
    check(
        "load-delivery-sent-at",
        rejects(&e, &|v| {
            v["inbox"] =
                serde_json::json!([{"id": thread(1), "text": "x", "thread_id": thread(2)}]);
            v["deliveries"] =
                serde_json::json!({thread(1): {"sent_at": MAX_SENT_AT + 1, "state": "new"}});
        }),
    );
    e.store.remove_state().unwrap();
    e.store.init(e.app.clone()).unwrap();
    e.state = e.store.load().unwrap();
    for (name, field, value) in [
        ("load-app-seq-app", "app_seq", serde_json::json!(1)),
        (
            "load-app-stale-last",
            "stale_seq_last",
            serde_json::json!(thread(1)),
        ),
        (
            "load-app-instances",
            "instances",
            serde_json::json!([{"id": instance(1), "pid": 1, "sessions": []}]),
        ),
        ("load-app-retry", "roster_retry_ms", serde_json::json!(1)),
        ("load-app-stale", "stale_seq", serde_json::json!(1)),
        ("load-app-pruned", "pruned_new", serde_json::json!(1)),
        (
            "load-app-digest",
            "roster_digest",
            serde_json::json!("a".repeat(64)),
        ),
        ("load-app-sent", "roster_sent_ms", serde_json::json!(1)),
        (
            "load-app-unsupported",
            "roster_unsupported_ms",
            serde_json::json!(1),
        ),
        ("load-app-failures", "roster_failures", serde_json::json!(1)),
    ] {
        check(name, rejects(&e, &|v| v[field] = value.clone()));
    }
    check(
        "load-app-deliveries",
        rejects(&e, &|v| {
            v["inbox"] =
                serde_json::json!([{"id": thread(1), "text": "x", "thread_id": thread(2)}]);
            v["deliveries"] = serde_json::json!({thread(1): {"sent_at": 0, "state": "new"}});
        }),
    );
}
