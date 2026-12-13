use std::{
    cell::RefCell,
    env,
    io::{self, BufReader, PipeReader, PipeWriter},
    sync::{Arc, Mutex},
    thread,
    time::{Duration, Instant},
};
use straps_message_client::{
    document::{Fallible, Pairing, provision_pair},
    pairing::*,
    test_support::{Fault, MemoryRelay, Tap},
};

fn check(name: &str, value: bool) {
    let inverted = env::var("STRAPS_PAIRING_INVERT").ok().as_deref() == Some(name);
    assert!(value != inverted, "{name}");
}

const ORIGIN: &str = "https://relay.example";

fn same(value: String) -> String {
    value
}

fn wrong(value: String) -> String {
    format!("{:06}", (value.parse::<u64>().unwrap() + 1) % SAS_MODULUS)
}

fn padded(value: String) -> String {
    format!("0000{value}")
}

fn editor_alone(
    relay: &MemoryRelay,
    secrets: EditorSecrets,
    lifetime: u64,
) -> (Fallible<Pairing>, String) {
    let log = Arc::new(Mutex::new(String::new()));
    let mut output = Tap {
        log: log.clone(),
        ..Tap::new("-", None, same)
    };
    let result = editor_session(EditorRun {
        transport: &mut relay.handle(),
        origin: ORIGIN,
        label: "x",
        provisioned: provision_pair(ORIGIN).unwrap(),
        secrets,
        timing: timing(lifetime),
        modulus: SAS_MODULUS,
        output: &mut output,
        input: &mut io::empty(),
        commit: &mut |_| Ok(()),
        rollback: &mut || Ok(()),
    });
    let log = log.lock().unwrap().clone();
    (result, log)
}

fn timing(lifetime: u64) -> Timing {
    Timing {
        lifetime: Duration::from_secs(lifetime),
        poll: Duration::from_millis(10),
        retry_pause: Duration::from_millis(10),
        commit_margin: Duration::from_secs(1),
    }
}

struct Run {
    editor: Fallible<Pairing>,
    app: Result<AppResult, String>,
    commits: usize,
    rollbacks: usize,
    expected: Pairing,
    expected_app: Pairing,
    expected_routes: Vec<straps_message_client::document::Route>,
    editor_log: String,
    app_log: String,
    relay: MemoryRelay,
}

struct Options {
    faults: Vec<Fault>,
    to_editor: fn(String) -> String,
    to_app: fn(String) -> String,
    lifetime: u64,
    app_lifetime: u64,
    start_app: bool,
    commit_fails: bool,
    rollback_fails: bool,
    scripted_import: Option<(&'static str, bool)>,
    label: &'static str,
    origin: &'static str,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            faults: vec![],
            to_editor: same,
            to_app: same,
            lifetime: 10,
            app_lifetime: 10,
            start_app: true,
            commit_fails: false,
            rollback_fails: false,
            scripted_import: None,
            label: "work laptop",
            origin: ORIGIN,
        }
    }
}

fn pipe() -> (PipeReader, PipeWriter) {
    io::pipe().unwrap()
}

fn run(options: Options) -> Run {
    let relay = MemoryRelay::default();
    for fault in options.faults {
        relay.fault(fault);
    }
    let secrets = EditorSecrets::random().unwrap();
    let code = secrets.code;
    let slot = derive(&code, ORIGIN).unwrap().slot;
    let provisioned = provision_pair(ORIGIN).unwrap();
    let expected = provisioned.editor.clone();
    let expected_app = provisioned.app.clone();
    let expected_routes = provisioned.routes.to_vec();
    let (editor_in, to_editor) = pipe();
    let (app_in, to_app) = pipe();
    let editor_log = Arc::new(Mutex::new(String::new()));
    let app_log = Arc::new(Mutex::new(String::new()));
    let app = {
        let relay = relay.clone();
        let app_log = app_log.clone();
        let start = options.start_app;
        thread::spawn(move || {
            if !start {
                drop(to_editor);
                return Err("app not started".to_string());
            }
            let began = Instant::now();
            while relay.stored(&slot, 1).is_none() {
                if began.elapsed() > Duration::from_secs(5) {
                    return Err("editor never opened the slot".to_string());
                }
                thread::sleep(Duration::from_millis(5));
            }
            if let Some((status, wrong_pair)) = options.scripted_import {
                drop(to_editor);
                return scripted_import(&relay, &code, status, wrong_pair);
            }
            let mut handle = relay.handle();
            let mut output = Tap {
                log: app_log,
                ..Tap::new(
                    "Type this number on the machine: ",
                    Some(to_editor),
                    options.to_editor,
                )
            };
            let mut input = BufReader::new(app_in);
            app_session(AppRun {
                transport: &mut handle,
                origin: ORIGIN,
                code,
                secrets: AppSecrets::random().unwrap(),
                timing: timing(options.app_lifetime),
                modulus: SAS_MODULUS,
                output: &mut output,
                input: &mut input,
            })
            .map_err(|e| e.to_string())
        })
    };
    let commits = RefCell::new(0);
    let rollbacks = RefCell::new(0);
    let mut handle = relay.handle();
    let mut output = Tap {
        log: editor_log.clone(),
        ..Tap::new(
            "Type this number on the phone: ",
            Some(to_app),
            options.to_app,
        )
    };
    let mut input = BufReader::new(editor_in);
    let editor = editor_session(EditorRun {
        transport: &mut handle,
        origin: options.origin,
        label: options.label,
        provisioned,
        secrets,
        timing: timing(options.lifetime),
        modulus: SAS_MODULUS,
        output: &mut output,
        input: &mut input,
        commit: &mut |_| {
            *commits.borrow_mut() += 1;
            if options.commit_fails {
                return Err("disk sync failed".into());
            }
            Ok(())
        },
        rollback: &mut || {
            *rollbacks.borrow_mut() += 1;
            if options.rollback_fails {
                return Err("disk sync failed".into());
            }
            Ok(())
        },
    });
    drop(output);
    let app = app.join().unwrap();
    let editor_log = editor_log.lock().unwrap().clone();
    let app_log = app_log.lock().unwrap().clone();
    Run {
        editor,
        app,
        commits: commits.into_inner(),
        rollbacks: rollbacks.into_inner(),
        expected,
        expected_app,
        expected_routes,
        editor_log,
        app_log,
        relay,
    }
}

#[test]
fn completes_and_confirms_both_sides() {
    let run = run(Options::default());
    let app = run.app.as_ref().unwrap();
    check(
        "editor-result",
        run.editor.as_ref().is_ok_and(|p| *p == run.expected),
    );
    check("commit-once", run.commits == 1 && run.rollbacks == 0);
    check("app-pairing", app.app == run.expected_app);
    check("app-label", app.label == "work laptop");
    check(
        "app-routes-pair",
        app.routes == run.expected_routes && app.routes.iter().all(|r| r.pair == run.expected.pair),
    );
    check(
        "code-shown",
        run.editor_log.contains("Pairing code: ")
            && run.editor_log.contains("Relay: https://relay.example"),
    );
    check(
        "machine-number-shown",
        run.editor_log.contains("Type this number on the phone: "),
    );
    check(
        "phone-number-shown",
        run.app_log.contains("Type this number on the machine: "),
    );
}

#[test]
fn wrong_phone_number_saves_nothing() {
    let run = run(Options {
        to_editor: wrong,
        app_lifetime: 3,
        ..Options::default()
    });
    check(
        "wrong-sas-rejected",
        run.editor
            .as_ref()
            .is_err_and(|e| e.to_string().contains("does not match")),
    );
    check("wrong-sas-no-commit", run.commits == 0);
    check("wrong-sas-app-fails", run.app.is_err());
}

#[test]
fn long_typed_number_is_refused() {
    let run = run(Options {
        to_editor: padded,
        app_lifetime: 3,
        ..Options::default()
    });
    check(
        "long-number-refused",
        run.editor
            .as_ref()
            .is_err_and(|e| e.to_string().contains("6-digit")),
    );
    check("long-number-no-commit", run.commits == 0);
}

#[test]
fn missing_expiry_header_is_refused() {
    let run = run(Options {
        faults: vec![Fault::NoExpires],
        ..Options::default()
    });
    check(
        "no-expiry-editor-refused",
        run.editor
            .as_ref()
            .is_err_and(|e| e.to_string().contains("Slot-Expires-In")),
    );
    check(
        "no-expiry-no-code",
        !run.editor_log.contains("Pairing code"),
    );
    check("no-expiry-no-commit", run.commits == 0);
}

#[test]
fn missing_expiry_header_stops_phone() {
    let relay = MemoryRelay::default();
    let code: [u8; 16] = straps_message_client::document::random_bytes().unwrap();
    let derived = derive(&code, ORIGIN).unwrap();
    let secrets = EditorSecrets::random().unwrap();
    let keys = editor_keys(&secrets.kem_seed, &secrets.exchange, &secrets.nonce).unwrap();
    let m1 = build_m1(&derived, &keys).unwrap();
    put(
        &relay,
        &derived.slot,
        1,
        &openssl::sha::sha256(&derived.write),
        &m1,
    );
    relay.fault(Fault::NoExpires);
    let mut output = Tap::new("-", None, same);
    let result = app_session(AppRun {
        transport: &mut relay.handle(),
        origin: ORIGIN,
        code,
        secrets: AppSecrets::random().unwrap(),
        timing: timing(3),
        modulus: SAS_MODULUS,
        output: &mut output,
        input: &mut io::empty(),
    });
    check(
        "no-expiry-phone-refused",
        result.is_err_and(|e| e.to_string().contains("Slot-Expires-In")),
    );
    check(
        "no-expiry-phone-no-m2",
        relay.stored(&derived.slot, 2).is_none(),
    );
}

#[test]
fn busy_relay_on_open_resets_code_lifetime() {
    let relay = MemoryRelay::default();
    relay.fault(Fault::Status {
        index: 1,
        status: 503,
        store: false,
        times: 150,
    });
    let began = Instant::now();
    let (_, log) = editor_alone(&relay, EditorSecrets::random().unwrap(), 3);
    let busy = began.elapsed() > Duration::from_millis(1500);
    check(
        "busy-open-notice",
        log.contains("The relay did not accept the session yet (status 503)"),
    );
    check(
        "busy-open-full-lifetime",
        busy && log.contains("The code expires in 2 seconds"),
    );
}

#[test]
fn pairing_disabled_relay_explained() {
    let relay = MemoryRelay::default();
    relay.fault(Fault::Status {
        index: 1,
        status: 404,
        store: false,
        times: 1,
    });
    let (result, log) = editor_alone(&relay, EditorSecrets::random().unwrap(), 3);
    check(
        "disabled-guidance",
        result.is_err_and(|e| e.to_string().contains("pairing disabled")),
    );
    check("disabled-no-code", !log.contains("Pairing code"));
}

#[test]
fn full_relay_explains_slot_expiry() {
    let relay = MemoryRelay::default();
    relay.fault(Fault::Status {
        index: 1,
        status: 429,
        store: false,
        times: 1,
    });
    let (result, _) = editor_alone(&relay, EditorSecrets::random().unwrap(), 3);
    check(
        "full-relay-guidance",
        result.is_err_and(|e| e.to_string().contains("Slots expire within 300 seconds")),
    );
}

#[test]
fn forged_answers_tell_editor_nothing_saved() {
    for (index, name) in [(2, "forged-m2-unsaved"), (4, "forged-m4-unsaved")] {
        let run = run(Options {
            faults: vec![Fault::ForeignMessage { index, times: 1 }],
            app_lifetime: 3,
            ..Options::default()
        });
        check(
            name,
            run.commits == 0
                && run.editor.as_ref().is_err_and(|e| {
                    let e = e.to_string();
                    e.contains("Do not approve routes")
                        && e.contains("Nothing was saved")
                        && e.contains("Cancel pairing")
                }),
        );
    }
}

#[test]
fn wrong_machine_number_is_not_confirmed() {
    let run = run(Options {
        to_app: wrong,
        ..Options::default()
    });
    check(
        "wrong-asas-editor-done",
        run.editor.is_ok() && run.commits == 1,
    );
    check(
        "wrong-asas-rejected",
        run.app.as_ref().is_err_and(|e| e.contains("not confirmed")),
    );
}

#[test]
fn retries_dropped_response_with_identical_bytes() {
    let run = run(Options {
        faults: vec![Fault::DropResponseAfterStore { index: 4, times: 1 }],
        ..Options::default()
    });
    check("dropped-completes", run.editor.is_ok() && run.app.is_ok());
    check(
        "dropped-retry-identical",
        run.relay
            .puts()
            .iter()
            .filter(|(i, _)| *i == 4)
            .map(|(_, s)| *s)
            .eq([201, 204]),
    );
}

#[test]
fn busy_relay_replies_are_retried() {
    let run = run(Options {
        faults: vec![
            Fault::Status {
                index: 1,
                status: 503,
                store: false,
                times: 2,
            },
            Fault::ReadStatus {
                index: 2,
                status: 503,
                times: 2,
            },
            Fault::Status {
                index: 3,
                status: 503,
                store: false,
                times: 2,
            },
            Fault::Status {
                index: 4,
                status: 408,
                store: false,
                times: 2,
            },
        ],
        ..Options::default()
    });
    check(
        "busy-editor-ok",
        run.editor.as_ref().is_ok_and(|p| *p == run.expected),
    );
    check("busy-app-ok", run.app.is_ok());
    check(
        "busy-retried",
        [1, 3, 4].iter().all(|n| {
            run.relay
                .puts()
                .iter()
                .filter(|(i, _)| i == n)
                .map(|(_, s)| *s)
                .take(2)
                .all(|s| s == 503 || s == 408)
        }),
    );
}

#[test]
fn forged_bundle_fails_with_security_message() {
    let run = run(Options {
        faults: vec![Fault::ForeignMessage { index: 3, times: 1 }],
        ..Options::default()
    });
    check(
        "forged-m3-app-message",
        run.app
            .as_ref()
            .is_err_and(|e| e.contains("Do not approve routes for this attempt")),
    );
    check(
        "forged-m3-no-commit",
        run.editor.is_err() && run.commits == 0,
    );
}

#[test]
fn import_status_lost_response_confirmed_by_read() {
    let run = run(Options {
        faults: vec![Fault::DropResponseAfterStore { index: 4, times: 3 }],
        ..Options::default()
    });
    check(
        "m4-read-phone-number",
        run.app_log.contains("Type this number on the machine: "),
    );
    check("m4-read-completes", run.app.is_ok() && run.editor.is_ok());
}

#[test]
fn import_status_unconfirmed_shows_no_number() {
    let run = run(Options {
        faults: vec![
            Fault::DropRequest { index: 4, times: 3 },
            Fault::DropRead {
                index: 4,
                times: usize::MAX,
            },
        ],
        lifetime: 3,
        ..Options::default()
    });
    check(
        "m4-unknown-error",
        run.app.as_ref().is_err_and(|e| {
            e.contains("could not confirm that the relay stored the import status")
        }),
    );
    check(
        "m4-unknown-no-number",
        !run.app_log.contains("Type this number on the machine: "),
    );
    check("m4-unknown-no-commit", run.commits == 0);
}

#[test]
fn import_status_foreign_read_shows_no_number() {
    let run = run(Options {
        faults: vec![
            Fault::ForeignThenDrop { index: 4, times: 1 },
            Fault::DropRequest { index: 4, times: 2 },
        ],
        lifetime: 3,
        ..Options::default()
    });
    check(
        "m4-foreign-error",
        run.app.as_ref().is_err_and(|e| {
            e.contains("could not confirm that the relay stored the import status")
        }),
    );
    check(
        "m4-foreign-no-number",
        !run.app_log.contains("Type this number on the machine: "),
    );
}

#[test]
fn import_status_rejected_shows_no_number() {
    let run = run(Options {
        faults: vec![Fault::ForeignMessage { index: 4, times: 1 }],
        lifetime: 3,
        ..Options::default()
    });
    check(
        "m4-rejected-error",
        run.app
            .as_ref()
            .is_err_and(|e| e.contains("relay returned 409 for pairing message 4")),
    );
    check(
        "m4-rejected-no-number",
        !run.app_log.contains("Type this number on the machine: "),
    );
}

#[test]
fn editor_session_validates_label_and_origin() {
    let label = run(Options {
        label: "bad\u{2028}label",
        start_app: false,
        ..Options::default()
    });
    check(
        "library-label",
        label
            .editor
            .as_ref()
            .is_err_and(|e| e.to_string().starts_with("label must be")),
    );
    let origin = run(Options {
        origin: "http://relay.example",
        start_app: false,
        ..Options::default()
    });
    check("library-origin", origin.editor.is_err());
    check(
        "library-nothing-sent",
        label.relay.puts().is_empty() && origin.relay.puts().is_empty(),
    );
}

#[test]
fn final_message_stored_despite_error_keeps_state() {
    let run = run(Options {
        faults: vec![Fault::Status {
            index: 5,
            status: 502,
            store: true,
            times: 3,
        }],
        ..Options::default()
    });
    check(
        "m5-stored-kept",
        run.editor.is_ok() && run.commits == 1 && run.rollbacks == 0,
    );
    check("m5-stored-app-ok", run.app.is_ok());
}

#[test]
fn final_message_lost_rolls_back() {
    let run = run(Options {
        faults: vec![Fault::Status {
            index: 5,
            status: 502,
            store: false,
            times: 3,
        }],
        app_lifetime: 3,
        ..Options::default()
    });
    check(
        "m5-lost-error",
        run.editor
            .as_ref()
            .is_err_and(|e| e.to_string().contains("nothing was saved")),
    );
    check("m5-lost-rollback", run.commits == 1 && run.rollbacks == 1);
    check("m5-lost-app-fails", run.app.is_err());
    check(
        "m5-lost-no-machine-number",
        !run.editor_log.contains("Type this number on the phone"),
    );
}

#[test]
fn final_message_unknown_removes_state() {
    let run = run(Options {
        faults: vec![
            Fault::DropRequest { index: 5, times: 3 },
            Fault::DropRead {
                index: 5,
                times: usize::MAX,
            },
        ],
        app_lifetime: 3,
        ..Options::default()
    });
    check(
        "m5-unknown-error",
        run.editor.as_ref().is_err_and(|e| {
            e.to_string().contains("could not confirm")
                && e.to_string().contains("nothing was saved")
        }),
    );
    check("m5-unknown-removed", run.commits == 1 && run.rollbacks == 1);
    check(
        "m5-unknown-no-machine-number",
        !run.editor_log.contains("Type this number on the phone"),
    );
}

#[test]
fn foreign_final_message_removes_state() {
    let run = run(Options {
        faults: vec![Fault::ForeignMessage { index: 5, times: 1 }],
        app_lifetime: 3,
        ..Options::default()
    });
    check(
        "m5-foreign-error",
        run.editor
            .as_ref()
            .is_err_and(|e| e.to_string().contains("nothing was saved")),
    );
    check("m5-foreign-removed", run.commits == 1 && run.rollbacks == 1);
    check(
        "m5-foreign-no-machine-number",
        !run.editor_log.contains("Type this number on the phone"),
    );
}

#[test]
fn final_message_lost_response_confirmed_by_read() {
    let run = run(Options {
        faults: vec![Fault::DropResponseAfterStore { index: 5, times: 3 }],
        app_lifetime: 3,
        ..Options::default()
    });
    check(
        "m5-read-confirms",
        run.editor.is_ok() && run.commits == 1 && run.rollbacks == 0,
    );
    check(
        "m5-read-machine-number",
        run.editor_log.contains("Type this number on the phone"),
    );
    check("m5-read-app-ok", run.app.is_ok());
}

#[test]
fn failed_save_explains_state() {
    let run = run(Options {
        commit_fails: true,
        app_lifetime: 3,
        ..Options::default()
    });
    check(
        "save-failure-message",
        run.editor.as_ref().is_err_and(|e| {
            let e = e.to_string();
            e.contains("saving the pairing failed: disk sync failed")
                && e.contains("delete the state directory with any .state-* file inside it")
        }),
    );
    check(
        "save-failure-no-final",
        run.commits == 1 && run.rollbacks == 0 && run.relay.puts().iter().all(|(i, _)| *i != 5),
    );
    check("save-failure-app-fails", run.app.is_err());
}

#[test]
fn failed_rollback_explains_cleanup() {
    let run = run(Options {
        faults: vec![Fault::Status {
            index: 5,
            status: 502,
            store: false,
            times: 3,
        }],
        rollback_fails: true,
        app_lifetime: 3,
        ..Options::default()
    });
    check(
        "rollback-failure-message",
        run.editor.as_ref().is_err_and(|e| {
            let e = e.to_string();
            e.contains(
                "stored the final message, and deleting the saved pairing failed: disk sync failed",
            ) && e.contains("Delete the state directory")
        }),
    );
    check(
        "rollback-failure-attempted",
        run.commits == 1 && run.rollbacks == 1,
    );
}

#[test]
fn rejected_reply_shows_failure() {
    let run = run(Options {
        faults: vec![Fault::Status {
            index: 2,
            status: 409,
            store: false,
            times: 1,
        }],
        lifetime: 2,
        ..Options::default()
    });
    check(
        "m2-conflict-message",
        run.app
            .as_ref()
            .is_err_and(|e| e.contains("The code may have been seen")),
    );
    check(
        "m2-conflict-no-commit",
        run.commits == 0 && run.editor.is_err(),
    );
}

#[test]
fn retries_bundle_with_identical_bytes() {
    let run = run(Options {
        faults: vec![Fault::DropResponseAfterStore { index: 3, times: 2 }],
        ..Options::default()
    });
    check("m3-retry-completes", run.editor.is_ok() && run.app.is_ok());
    check(
        "m3-retry-identical",
        run.relay
            .puts()
            .iter()
            .filter(|(i, _)| *i == 3)
            .map(|(_, s)| *s)
            .eq([201, 204, 204]),
    );
}

fn put(relay: &MemoryRelay, slot: &str, index: u8, prefix: &[u8], message: &[u8]) {
    let reply = relay
        .handle()
        .put(slot, index, &[prefix, message].concat())
        .unwrap();
    assert_eq!(reply.status, 201, "attacker put {index}");
}

fn scripted_import(
    relay: &MemoryRelay,
    code: &[u8; 16],
    status: &str,
    wrong_pair: bool,
) -> Result<AppResult, String> {
    let derived = derive(code, ORIGIN).unwrap();
    let slot = derived.slot.clone();
    let m1 = wait(relay, &slot, 1);
    let first = read_m1(&derived, &m1).unwrap();
    let secrets = AppSecrets::random().unwrap();
    let (m2, shared) = build_m2(&derived, &m1, &first, &secrets.exchange, None).unwrap();
    put(relay, &slot, 2, &derived.write, &m2);
    let keys = session_keys(&derived, &m1, &m2, &shared).unwrap();
    let m3 = wait(relay, &slot, 3);
    let bundle: Bundle = serde_json::from_slice(
        unpad_bundle(&open(&keys.editor, &aad(b"m3", &[&m1, &m2]), &m3).unwrap()).unwrap(),
    )
    .unwrap();
    let imported = Status {
        v: 1,
        status: status.into(),
        pair: if wrong_pair {
            "f".repeat(32)
        } else {
            bundle.app.pair.clone()
        },
    };
    let m4 = seal(
        &keys.app,
        &[3; 12],
        &aad(b"m4", &[&m1, &m2, &m3]),
        &serde_json::to_vec(&imported).unwrap(),
    )
    .unwrap();
    put(relay, &slot, 4, &derived.write, &m4);
    Err("scripted phone".into())
}

fn scripted_editor(
    relay: &MemoryRelay,
    code: [u8; 16],
    provisioned: straps_message_client::document::Provisioned,
    nonce: Option<[u8; 32]>,
    final_pair: Option<String>,
    padded: bool,
) -> thread::JoinHandle<()> {
    let relay = relay.clone();
    thread::spawn(move || {
        let derived = derive(&code, ORIGIN).unwrap();
        let slot = derived.slot.clone();
        let secrets = EditorSecrets::random().unwrap();
        let keys = editor_keys(&secrets.kem_seed, &secrets.exchange, &secrets.nonce).unwrap();
        let m1 = build_m1(&derived, &keys).unwrap();
        put(&relay, &slot, 1, &openssl::sha::sha256(&derived.write), &m1);
        let m2 = wait(&relay, &slot, 2);
        let shared = read_m2(&derived, &m1, &m2, &keys).unwrap();
        let session = session_keys(&derived, &m1, &m2, &shared).unwrap();
        let bundle = Bundle {
            v: 1,
            r: straps_message_client::document::hex(&nonce.unwrap_or(keys.nonce)),
            label: "work laptop".into(),
            app: provisioned.app.clone(),
            routes: provisioned.routes.to_vec(),
        };
        let m3 = seal(
            &session.editor,
            &[1; 12],
            &aad(b"m3", &[&m1, &m2]),
            &if padded {
                pad_bundle(&serde_json::to_vec(&bundle).unwrap()).unwrap()
            } else {
                serde_json::to_vec(&bundle).unwrap()
            },
        )
        .unwrap();
        put(&relay, &slot, 3, &derived.write, &m3);
        let Some(m4) = poll(&relay, &slot, 4, Duration::from_secs(3)) else {
            return;
        };
        let committed = Status {
            v: 1,
            status: "committed".into(),
            pair: final_pair.unwrap_or_else(|| provisioned.app.pair.clone()),
        };
        let m5 = seal(
            &session.commit,
            &[2; 12],
            &aad(b"m5", &[&m1, &m2, &m3, &m4]),
            &serde_json::to_vec(&committed).unwrap(),
        )
        .unwrap();
        put(&relay, &slot, 5, &derived.write, &m5);
    })
}

fn scripted_phone_run(
    nonce: Option<[u8; 32]>,
    final_pair: Option<String>,
    typed: &str,
    padded: bool,
) -> (Fallible<AppResult>, String) {
    let relay = MemoryRelay::default();
    let code: [u8; 16] = straps_message_client::document::random_bytes().unwrap();
    let derived = derive(&code, ORIGIN).unwrap();
    let editor = scripted_editor(
        &relay,
        code,
        provision_pair(ORIGIN).unwrap(),
        nonce,
        final_pair,
        padded,
    );
    wait(&relay, &derived.slot, 1);
    let mut output = Tap::new("-", None, same);
    let result = app_session(AppRun {
        transport: &mut relay.handle(),
        origin: ORIGIN,
        code,
        secrets: AppSecrets::random().unwrap(),
        timing: timing(5),
        modulus: SAS_MODULUS,
        output: &mut output,
        input: &mut typed.as_bytes(),
    });
    editor.join().unwrap();
    let log = output.log.lock().unwrap().clone();
    (result, log)
}

fn poll(relay: &MemoryRelay, slot: &str, index: u8, limit: Duration) -> Option<Vec<u8>> {
    let began = Instant::now();
    while began.elapsed() < limit {
        if let Some(body) = relay.stored(slot, index) {
            return Some(body);
        }
        thread::sleep(Duration::from_millis(5));
    }
    None
}

fn wait(relay: &MemoryRelay, slot: &str, index: u8) -> Vec<u8> {
    let began = Instant::now();
    loop {
        if let Some(body) = relay.stored(slot, index) {
            return body;
        }
        assert!(
            began.elapsed() < Duration::from_secs(5),
            "attacker wait {index}"
        );
        thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn substituted_final_message_does_not_confirm_phone() {
    let (result, log) = scripted_phone_run(None, None, "000000", true);
    check(
        "substitution-not-confirmed",
        result.is_err_and(|e| e.to_string().contains("not confirmed")),
    );
    check(
        "substitution-reached-m5",
        log.contains("Type this number on the machine"),
    );
}

#[test]
fn phone_refuses_nonce_without_commitment() {
    let (result, log) = scripted_phone_run(Some([7; 32]), None, "000000", true);
    check("uncommitted-nonce-refused", result.is_err());
    check(
        "uncommitted-nonce-no-number",
        !log.contains("Type this number on the machine"),
    );
}

#[test]
fn phone_refuses_unpadded_bundle() {
    let (result, log) = scripted_phone_run(None, None, "000000", false);
    check(
        "unpadded-bundle-refused",
        result.is_err_and(|e| e.to_string().contains("Do not approve routes")),
    );
    check(
        "unpadded-bundle-no-number",
        !log.contains("Type this number on the machine"),
    );
}

#[test]
fn phone_refuses_final_status_for_other_pair() {
    let (result, _) = scripted_phone_run(None, Some("f".repeat(32)), "000000", true);
    check(
        "final-other-pair-refused",
        result.is_err_and(|e| {
            e.to_string()
                .contains("machine reported a different pairing")
        }),
    );
}

#[test]
fn editor_refuses_import_status_for_other_pair() {
    let run = run(Options {
        scripted_import: Some(("imported", true)),
        ..Options::default()
    });
    check(
        "import-other-pair-refused",
        run.editor
            .as_ref()
            .is_err_and(|e| e.to_string().contains("phone reported a different pairing")),
    );
    check("import-other-pair-no-commit", run.commits == 0);
}

#[test]
fn editor_refuses_wrong_import_status() {
    let run = run(Options {
        scripted_import: Some(("committed", false)),
        ..Options::default()
    });
    check(
        "import-wrong-status-refused",
        run.editor
            .as_ref()
            .is_err_and(|e| e.to_string().contains("phone reported a different pairing")),
    );
    check("import-wrong-status-no-commit", run.commits == 0);
}

#[test]
fn short_relay_deadline_saves_nothing() {
    let run = run(Options {
        faults: vec![Fault::ExpiresIn(1)],
        app_lifetime: 3,
        ..Options::default()
    });
    check("short-header-no-commit", run.commits == 0);
    check(
        "short-header-error",
        run.editor.as_ref().is_err_and(|e| {
            e.to_string().contains("too little session time") || e.to_string().contains("expired")
        }),
    );
}

#[test]
fn busy_relay_until_deadline_expires() {
    let began = Instant::now();
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let run = run(Options {
            faults: vec![Fault::ReadStatus {
                index: 2,
                status: 503,
                times: usize::MAX,
            }],
            lifetime: 1,
            start_app: false,
            ..Options::default()
        });
        let _ = sender.send(run.editor.map(|_| ()).map_err(|e| e.to_string()));
    });
    let editor = receiver.recv_timeout(Duration::from_secs(10));
    check(
        "busy-deadline-expired",
        editor.as_ref().is_ok_and(|result| {
            result.as_ref().is_err_and(|e| {
                e.contains("pairing session expired") && e.contains("Nothing was saved")
            })
        }),
    );
    check(
        "busy-deadline-bounded",
        began.elapsed() < Duration::from_secs(4),
    );
}

#[test]
fn inflated_relay_deadline_keeps_local_limit() {
    let began = Instant::now();
    let run = run(Options {
        faults: vec![Fault::ExpiresIn(30)],
        lifetime: 1,
        start_app: false,
        ..Options::default()
    });
    check(
        "inflated-expires",
        run.editor
            .as_ref()
            .is_err_and(|e| e.to_string().contains("expired")),
    );
    check(
        "inflated-local-limit",
        began.elapsed() < Duration::from_secs(4),
    );
}

#[test]
fn overflowing_relay_deadline_keeps_local_limit() {
    let began = Instant::now();
    let run = run(Options {
        faults: vec![Fault::ExpiresIn(u64::MAX)],
        lifetime: 1,
        start_app: false,
        ..Options::default()
    });
    check(
        "overflow-expires",
        run.editor
            .as_ref()
            .is_err_and(|e| e.to_string().contains("expired")),
    );
    check(
        "overflow-local-limit",
        began.elapsed() < Duration::from_secs(4),
    );
}

#[test]
fn unreachable_relay_shows_no_code() {
    let relay = MemoryRelay::default();
    relay.fault(Fault::Unreachable);
    let log = Arc::new(Mutex::new(String::new()));
    let mut output = Tap {
        log: log.clone(),
        ..Tap::new("-", None, same)
    };
    let commits = RefCell::new(0);
    let result = editor_session(EditorRun {
        transport: &mut relay.handle(),
        origin: ORIGIN,
        label: "x",
        provisioned: provision_pair(ORIGIN).unwrap(),
        secrets: EditorSecrets::random().unwrap(),
        timing: timing(5),
        modulus: SAS_MODULUS,
        output: &mut output,
        input: &mut io::empty(),
        commit: &mut |_| {
            *commits.borrow_mut() += 1;
            Ok(())
        },
        rollback: &mut || Ok(()),
    });
    check("unreachable-error", result.is_err());
    check(
        "unreachable-no-code",
        !log.lock().unwrap().contains("Pairing code"),
    );
    check("unreachable-no-commit", *commits.borrow() == 0);
}

#[test]
fn occupied_slot_aborts() {
    let relay = MemoryRelay::default();
    let secrets = EditorSecrets::random().unwrap();
    relay.create(&derive(&secrets.code, ORIGIN).unwrap().slot);
    let log = Arc::new(Mutex::new(String::new()));
    let mut output = Tap {
        log: log.clone(),
        ..Tap::new("-", None, same)
    };
    let result = editor_session(EditorRun {
        transport: &mut relay.handle(),
        origin: ORIGIN,
        label: "x",
        provisioned: provision_pair(ORIGIN).unwrap(),
        secrets,
        timing: timing(5),
        modulus: SAS_MODULUS,
        output: &mut output,
        input: &mut io::empty(),
        commit: &mut |_| Ok(()),
        rollback: &mut || Ok(()),
    });
    check(
        "occupied-error",
        result
            .as_ref()
            .is_err_and(|e| e.to_string().contains("409")),
    );
    check(
        "occupied-no-code",
        !log.lock().unwrap().contains("Pairing code"),
    );
    check(
        "occupied-single-attempt",
        relay.puts().iter().filter(|(i, _)| *i == 1).count() == 1,
    );
}

fn attack_trials(run_production_check: bool) -> usize {
    let modulus = 256;
    let provisioned = provision_pair(ORIGIN).unwrap();
    let mut successes = 0;
    for trial in 0..2048u32 {
        let mut code = [0u8; 16];
        code[..4].copy_from_slice(&trial.to_be_bytes());
        let derived = derive(&code, ORIGIN).unwrap();
        let seed = |tag: u8| {
            let mut bytes = [tag; 64];
            bytes[..4].copy_from_slice(&trial.to_be_bytes());
            bytes
        };
        let editor = editor_keys(&seed(1), &array(&seed(2)), &array(&seed(3))).unwrap();
        let m1 = build_m1(&derived, &editor).unwrap();
        let first = read_m1(&derived, &m1).unwrap();
        let (m2, shared) = build_m2(
            &derived,
            &m1,
            &first,
            &array(&seed(4)),
            Some(&array(&seed(5))),
        )
        .unwrap();
        let editor_keys_ = session_keys(&derived, &m1, &m2, &shared).unwrap();
        let target = phone_number(&editor_keys_, &editor.nonce, modulus).unwrap();
        let attacker = editor_keys(&seed(6), &array(&seed(7)), &array(&seed(8))).unwrap();
        let m1_a = build_m1(&derived, &attacker).unwrap();
        let first_a = read_m1(&derived, &m1_a).unwrap();
        let (m2_a, shared_a) = build_m2(
            &derived,
            &m1_a,
            &first_a,
            &array(&seed(9)),
            Some(&array(&seed(10))),
        )
        .unwrap();
        let app_keys = session_keys(&derived, &m1_a, &m2_a, &shared_a).unwrap();
        let candidates = std::iter::once(attacker.nonce)
            .chain((0..1024u32).map(|n| array(&[&n.to_be_bytes()[..], &[0u8; 28]].concat())));
        let accepted = |nonce: &[u8; 32]| {
            let bundle = Bundle {
                v: 1,
                r: straps_message_client::document::hex(nonce),
                label: "work laptop".into(),
                app: provisioned.app.clone(),
                routes: provisioned.routes.to_vec(),
            };
            !run_production_check || validate_bundle(&bundle, ORIGIN, &first_a.commitment).is_ok()
        };
        if candidates
            .filter(|nonce| phone_number(&app_keys, nonce, modulus).unwrap() == target)
            .any(|nonce| accepted(&nonce))
        {
            successes += 1;
        }
    }
    successes
}

fn array<const N: usize>(bytes: &[u8]) -> [u8; N] {
    let mut out = [0; N];
    out.copy_from_slice(&bytes[..N]);
    out
}

#[test]
fn reduced_number_attack_is_bounded_by_commitment() {
    let bypass = env::var("STRAPS_PAIRING_BYPASS_COMMIT").is_ok();
    let successes = attack_trials(!bypass);
    check("attack-bounded", successes <= 24);
}

#[test]
fn bypassed_commitment_lets_attack_succeed() {
    check("bypass-succeeds", attack_trials(false) > 1900);
}

#[test]
fn counterfactuals() {
    if env::var_os("STRAPS_PAIRING_INVERT").is_some()
        || env::var_os("STRAPS_PAIRING_BYPASS_COMMIT").is_some()
    {
        return;
    }
    let cases: &[(&str, &[&str])] = &[
        (
            "completes_and_confirms_both_sides",
            &[
                "editor-result",
                "commit-once",
                "app-pairing",
                "app-label",
                "app-routes-pair",
                "code-shown",
                "machine-number-shown",
                "phone-number-shown",
            ],
        ),
        (
            "wrong_phone_number_saves_nothing",
            &[
                "wrong-sas-rejected",
                "wrong-sas-no-commit",
                "wrong-sas-app-fails",
            ],
        ),
        (
            "wrong_machine_number_is_not_confirmed",
            &["wrong-asas-editor-done", "wrong-asas-rejected"],
        ),
        (
            "retries_dropped_response_with_identical_bytes",
            &["dropped-completes", "dropped-retry-identical"],
        ),
        (
            "busy_relay_replies_are_retried",
            &["busy-editor-ok", "busy-app-ok", "busy-retried"],
        ),
        (
            "forged_bundle_fails_with_security_message",
            &["forged-m3-app-message", "forged-m3-no-commit"],
        ),
        (
            "import_status_lost_response_confirmed_by_read",
            &["m4-read-phone-number", "m4-read-completes"],
        ),
        (
            "import_status_unconfirmed_shows_no_number",
            &[
                "m4-unknown-error",
                "m4-unknown-no-number",
                "m4-unknown-no-commit",
            ],
        ),
        (
            "import_status_foreign_read_shows_no_number",
            &["m4-foreign-error", "m4-foreign-no-number"],
        ),
        (
            "import_status_rejected_shows_no_number",
            &["m4-rejected-error", "m4-rejected-no-number"],
        ),
        (
            "editor_session_validates_label_and_origin",
            &["library-label", "library-origin", "library-nothing-sent"],
        ),
        (
            "final_message_stored_despite_error_keeps_state",
            &["m5-stored-kept", "m5-stored-app-ok"],
        ),
        (
            "final_message_lost_rolls_back",
            &[
                "m5-lost-error",
                "m5-lost-rollback",
                "m5-lost-app-fails",
                "m5-lost-no-machine-number",
            ],
        ),
        (
            "final_message_unknown_removes_state",
            &[
                "m5-unknown-error",
                "m5-unknown-removed",
                "m5-unknown-no-machine-number",
            ],
        ),
        (
            "foreign_final_message_removes_state",
            &[
                "m5-foreign-error",
                "m5-foreign-removed",
                "m5-foreign-no-machine-number",
            ],
        ),
        (
            "final_message_lost_response_confirmed_by_read",
            &[
                "m5-read-confirms",
                "m5-read-machine-number",
                "m5-read-app-ok",
            ],
        ),
        (
            "failed_save_explains_state",
            &[
                "save-failure-message",
                "save-failure-no-final",
                "save-failure-app-fails",
            ],
        ),
        (
            "failed_rollback_explains_cleanup",
            &["rollback-failure-message", "rollback-failure-attempted"],
        ),
        (
            "rejected_reply_shows_failure",
            &["m2-conflict-message", "m2-conflict-no-commit"],
        ),
        (
            "retries_bundle_with_identical_bytes",
            &["m3-retry-completes", "m3-retry-identical"],
        ),
        (
            "substituted_final_message_does_not_confirm_phone",
            &["substitution-not-confirmed", "substitution-reached-m5"],
        ),
        (
            "short_relay_deadline_saves_nothing",
            &["short-header-no-commit", "short-header-error"],
        ),
        (
            "busy_relay_until_deadline_expires",
            &["busy-deadline-expired", "busy-deadline-bounded"],
        ),
        (
            "inflated_relay_deadline_keeps_local_limit",
            &["inflated-expires", "inflated-local-limit"],
        ),
        (
            "phone_refuses_nonce_without_commitment",
            &["uncommitted-nonce-refused", "uncommitted-nonce-no-number"],
        ),
        (
            "phone_refuses_unpadded_bundle",
            &["unpadded-bundle-refused", "unpadded-bundle-no-number"],
        ),
        (
            "phone_refuses_final_status_for_other_pair",
            &["final-other-pair-refused"],
        ),
        (
            "editor_refuses_import_status_for_other_pair",
            &["import-other-pair-refused", "import-other-pair-no-commit"],
        ),
        (
            "editor_refuses_wrong_import_status",
            &[
                "import-wrong-status-refused",
                "import-wrong-status-no-commit",
            ],
        ),
        (
            "overflowing_relay_deadline_keeps_local_limit",
            &["overflow-expires", "overflow-local-limit"],
        ),
        (
            "unreachable_relay_shows_no_code",
            &[
                "unreachable-error",
                "unreachable-no-code",
                "unreachable-no-commit",
            ],
        ),
        (
            "occupied_slot_aborts",
            &[
                "occupied-error",
                "occupied-no-code",
                "occupied-single-attempt",
            ],
        ),
        (
            "forged_answers_tell_editor_nothing_saved",
            &["forged-m2-unsaved", "forged-m4-unsaved"],
        ),
        (
            "long_typed_number_is_refused",
            &["long-number-refused", "long-number-no-commit"],
        ),
        (
            "missing_expiry_header_is_refused",
            &[
                "no-expiry-editor-refused",
                "no-expiry-no-code",
                "no-expiry-no-commit",
            ],
        ),
        (
            "missing_expiry_header_stops_phone",
            &["no-expiry-phone-refused", "no-expiry-phone-no-m2"],
        ),
        (
            "busy_relay_on_open_resets_code_lifetime",
            &["busy-open-notice", "busy-open-full-lifetime"],
        ),
        ("full_relay_explains_slot_expiry", &["full-relay-guidance"]),
        (
            "pairing_disabled_relay_explained",
            &["disabled-guidance", "disabled-no-code"],
        ),
        (
            "reduced_number_attack_is_bounded_by_commitment",
            &["attack-bounded"],
        ),
        (
            "bypassed_commitment_lets_attack_succeed",
            &["bypass-succeeds"],
        ),
    ];
    let failures: Vec<String> = thread::scope(|scope| {
        let jobs: Vec<_> = cases
            .iter()
            .flat_map(|(test, names)| names.iter().map(move |name| (*test, *name)))
            .map(|(test, name)| {
                scope.spawn(move || {
                    let output = std::process::Command::new(env::current_exe().unwrap())
                        .args(["--exact", test, "--nocapture"])
                        .env("STRAPS_PAIRING_INVERT", name)
                        .output()
                        .unwrap();
                    let stderr = String::from_utf8_lossy(&output.stderr);
                    if output.status.success()
                        || !stderr.contains("panicked at")
                        || !stderr.contains(name)
                    {
                        Some(format!("counterfactual did not fire: {name}"))
                    } else {
                        None
                    }
                })
            })
            .collect();
        jobs.into_iter().filter_map(|j| j.join().unwrap()).collect()
    });
    assert!(failures.is_empty(), "{failures:?}");
    let output = std::process::Command::new(env::current_exe().unwrap())
        .args(["--exact", "reduced_number_attack_is_bounded_by_commitment"])
        .env("STRAPS_PAIRING_BYPASS_COMMIT", "1")
        .output()
        .unwrap();
    assert!(
        !output.status.success(),
        "commitment bypass did not break the attack bound"
    );
}
