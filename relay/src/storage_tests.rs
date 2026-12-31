use crate::store::{Operation, Outcome, Store};
use std::{
    collections::BTreeMap,
    net::TcpListener,
    process::{Child, Command, Stdio},
    time::Duration,
};

struct Backend(Child);

impl Drop for Backend {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

pub(crate) fn check(name: &str, condition: bool) {
    if std::env::var_os("STRAPS_RELAY_LIST_CHECKS").is_some() {
        eprintln!("relay-check {name}");
    }
    let invert = std::env::var("STRAPS_RELAY_INVERT").as_deref() == Ok(name);
    assert!(condition ^ invert, "check failed: {name}");
}

async fn start_backend() -> (Backend, tempfile::TempDir, Store, u16) {
    let guard = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = guard.local_addr().unwrap().port();
    let directory = tempfile::tempdir().unwrap();
    drop(guard);
    let _backend = Backend(
        Command::new("kvrocks")
            .args(["--bind", "127.0.0.1", "--port", &port.to_string(), "--dir"])
            .arg(directory.path())
            .arg("--log-dir")
            .arg(directory.path())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let store = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Ok(store) = Store::connect(&format!("redis://127.0.0.1:{port}/")).await {
                break store;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    (_backend, directory, store, port)
}

#[tokio::test]
async fn expiry_and_clock_rollback() {
    const TTL: u64 = 604_800_000;
    let (_backend, _directory, store, port) = start_backend().await;
    let route = "00000000000000000000000000000011";
    let id = "00000000000000000000000000000022";
    let old = "00000000000000000000000000000033";
    let replacement = "00000000000000000000000000000044";
    store
        .register(
            &BTreeMap::from([(route.to_owned(), "pair:editor-to-app".to_owned())]),
            true,
        )
        .await
        .unwrap();
    let put = |id, token| Operation::Put {
        id,
        token,
        payload: b"\0\xff\r\n",
    };
    let put_at = |time, id, token| store.apply(route, put(id, token), time);
    check(
        "initial-enqueue",
        matches!(put_at(100, id, old).await.unwrap(), Outcome::Created),
    );
    for (time, other) in [
        (90, "00000000000000000000000000000055"),
        (80, "00000000000000000000000000000066"),
    ] {
        check(
            "rollback-enqueue",
            matches!(put_at(time, other, other).await.unwrap(), Outcome::Created),
        );
    }
    check(
        "live-before-deadline",
        matches!(store.apply(route, Operation::Peek, 99 + TTL).await.unwrap(), Outcome::Message { token, .. } if token == old),
    );
    check(
        "expired-at-ack",
        matches!(
            store
                .apply(route, Operation::Ack(old), 100 + TTL)
                .await
                .unwrap(),
            Outcome::Missing
        ),
    );
    check(
        "expired-after-rollback",
        matches!(
            store
                .apply(route, Operation::Peek, 100 + TTL)
                .await
                .unwrap(),
            Outcome::Empty
        ),
    );
    check(
        "reuse-expired-id",
        matches!(
            put_at(100 + TTL, id, replacement).await.unwrap(),
            Outcome::Created
        ),
    );
    check(
        "stale-ack",
        matches!(
            store
                .apply(route, Operation::Ack(old), 100 + TTL)
                .await
                .unwrap(),
            Outcome::Missing
        ),
    );
    check(
        "replacement-left",
        matches!(store.apply(route, Operation::Peek, 100 + TTL).await.unwrap(), Outcome::Message { token, .. } if token == replacement),
    );
    check(
        "prune-result",
        matches!(
            store
                .apply(route, Operation::Prune, 100 + 2 * TTL)
                .await
                .unwrap(),
            Outcome::Pruned
        ),
    );
    let mut conn = redis::Client::open(format!("redis://127.0.0.1:{port}/"))
        .unwrap()
        .get_multiplexed_async_connection()
        .await
        .unwrap();
    let count: usize = redis::cmd("LLEN")
        .arg(format!("straps-relay:v1:queue:{route}"))
        .query_async(&mut conn)
        .await
        .unwrap();
    check("prune-removed", count == 0);
}

fn pair(n: u32) -> serde_json::Value {
    let route = |d, direction| {
        serde_json::json!({
            "id": format!("{:032x}", n * 2 + d), "pair": format!("{n:032x}"), "direction": direction,
            "send_sha256": format!("{:064x}", n * 4 + d * 2), "receive_sha256": format!("{:064x}", n * 4 + d * 2 + 1),
        })
    };
    serde_json::json!([route(0u32, "editor-to-app"), route(1, "app-to-editor")])
}

fn config(routes: serde_json::Value) -> crate::config::Config {
    crate::config::Config::parse(
        serde_json::json!({"listen":"127.0.0.1:0", "routes":routes})
            .to_string()
            .as_bytes(),
    )
    .unwrap()
}

#[tokio::test]
async fn live_registration() {
    use crate::live::{Live, WriteError};
    use std::time::Instant;
    let deadline = Instant::now() + Duration::from_secs(120);
    check(
        "live-error-status",
        crate::admin::write_status(WriteError::Unavailable("unconfirmed".into())).as_u16() == 503
            && crate::admin::write_status(WriteError::Conflict).as_u16() == 409
            && crate::admin::write_status(WriteError::Denied).as_u16() == 403,
    );
    let (_backend, _directory, store, port) = start_backend().await;
    let base = config(pair(1));
    check(
        "live-missing",
        Live::open(base.clone(), store.clone()).await.is_err(),
    );
    store.register(&base.registry(), true).await.unwrap();
    let mut extra = pair(1);
    extra
        .as_array_mut()
        .unwrap()
        .extend(pair(2).as_array().unwrap().clone());
    check(
        "live-legacy-omitted-pair",
        Live::open(config(extra), store.clone()).await.is_err(),
    );
    let live = Live::open(base.clone(), store.clone()).await.unwrap();
    let before = live.snapshot();
    let independent = Live::open(base.clone(), store.clone()).await.unwrap();
    let two = pair(2).to_string();
    check(
        "live-expired-enroll",
        live.replace_approver(None, Some("expired"), Some(Instant::now()))
            .await
            == Err(WriteError::Denied),
    );
    live.replace_approver(None, Some("first"), Some(deadline))
        .await
        .unwrap();
    independent
        .replace_approver(Some("first"), None, None)
        .await
        .unwrap();
    check(
        "live-revoked-before-commit",
        live.approve(&two, "first", "incremented", deadline).await == Err(WriteError::Denied)
            && live.snapshot().routes.len() == 2
            && live.approver().await.unwrap().is_none(),
    );
    live.replace_approver(None, Some("first"), Some(deadline))
        .await
        .unwrap();
    check(
        "live-expired-approval",
        live.approve(&two, "first", "expired", Instant::now()).await == Err(WriteError::Denied),
    );
    store
        .lose_commit_reply
        .store(true, std::sync::atomic::Ordering::SeqCst);
    check(
        "live-lost-reply",
        live.approve(&two, "first", "incremented", deadline)
            .await
            .is_ok()
            && live.approver().await.unwrap().as_deref() == Some("incremented"),
    );
    check(
        "live-published",
        before.routes.len() == 2 && live.snapshot().routes.len() == 4,
    );
    let version = store.registry().await.unwrap()["version"].clone();
    check(
        "live-retry",
        live.approve(&two, "incremented", "incremented", deadline)
            .await
            .is_ok()
            && store.registry().await.unwrap()["version"] == version,
    );
    let mut altered = pair(2);
    altered[0]["send_sha256"] = serde_json::json!("a".repeat(64));
    check(
        "live-retry-conflict",
        live.approve(&altered.to_string(), "incremented", "unused", deadline)
            .await
            == Err(WriteError::Conflict),
    );
    check(
        "live-static-retry",
        live.approve(&pair(1).to_string(), "incremented", "unused", deadline)
            .await
            == Err(WriteError::Conflict),
    );
    let mut clash = pair(3);
    clash[0]["send_sha256"] = pair(2)[1]["receive_sha256"].clone();
    check(
        "live-cross-digest",
        live.approve(&clash.to_string(), "incremented", "unused", deadline)
            .await
            == Err(WriteError::Conflict),
    );
    let (a, b) = tokio::join!(
        live.replace_approver(Some("incremented"), Some("first"), Some(deadline)),
        independent.replace_approver(Some("incremented"), Some("second"), Some(deadline))
    );
    check("live-approver-cas", a.is_ok() ^ b.is_ok());
    let winner = if a.is_ok() { "first" } else { "second" };
    check(
        "live-approver-read",
        live.approver().await.unwrap().as_deref() == Some(winner),
    );
    let three = pair(3).to_string();
    let four = pair(4).to_string();
    let (a, b) = tokio::join!(
        live.approve(&three, winner, winner, deadline),
        independent.approve(&four, winner, winner, deadline)
    );
    check("live-independent-commits", a.is_ok() && b.is_ok());
    let mut updated = pair(1);
    updated[0]["send_sha256"] = serde_json::json!("f".repeat(64));
    updated
        .as_array_mut()
        .unwrap()
        .extend(pair(5).as_array().unwrap().clone());
    let restarted = Live::open(config(updated.clone()), store.clone())
        .await
        .unwrap();
    check(
        "live-restart",
        restarted.snapshot().routes.len() == 10
            && restarted.approver().await.unwrap().as_deref() == Some(winner),
    );
    check(
        "live-omission",
        Live::open(base, store.clone()).await.is_err(),
    );
    check(
        "live-clear",
        restarted
            .replace_approver(Some(winner), None, None)
            .await
            .is_ok()
            && restarted.approver().await.unwrap().is_none(),
    );
    let mut conn = redis::Client::open(format!("redis://127.0.0.1:{port}/"))
        .unwrap()
        .get_multiplexed_async_connection()
        .await
        .unwrap();
    redis::cmd("HDEL")
        .arg("straps-relay:v1:registry")
        .arg(format!("pair:{:032x}", 2))
        .query_async::<i64>(&mut conn)
        .await
        .unwrap();
    check(
        "live-damaged-restart",
        Live::open(config(updated), store.clone()).await.is_err(),
    );
    check(
        "live-damaged-write",
        matches!(
            restarted
                .approve(&pair(6).to_string(), winner, winner, deadline)
                .await,
            Err(WriteError::Unavailable(_))
        ) && restarted
            .replace_approver(None, Some("first"), Some(deadline))
            .await
            .is_err(),
    );
    redis::cmd("HSET")
        .arg("straps-relay:v1:registry")
        .arg("approver")
        .arg("x".repeat(65537))
        .query_async::<i64>(&mut conn)
        .await
        .unwrap();
    check("live-oversized-field", store.registry().await.is_err());
}

#[tokio::test]
async fn duplicate_submit_wakes_waiter() {
    let (_backend, _directory, store, _port) = start_backend().await;
    let base = config(pair(1));
    store.register(&base.registry(), true).await.unwrap();
    let live = crate::live::Live::open(base, store.clone()).await.unwrap();
    let app = crate::App::new(live, store, None);
    let route = format!("{:032x}", 2);
    let id = format!("{:032x}", 7);
    let (first, second) = ("1".repeat(32), "2".repeat(32));
    let put = |token| Operation::Put {
        id: &id,
        token,
        payload: b"woken",
    };
    check(
        "wake-created",
        app.submit(&route, put(&first)).await == Ok(Outcome::Created),
    );
    let waiters = app.waiters_for(&route);
    let notified = waiters.notify.notified();
    tokio::pin!(notified);
    notified.as_mut().enable();
    check(
        "wake-duplicate",
        app.submit(&route, put(&second)).await == Ok(Outcome::Duplicate),
    );
    check(
        "wake-duplicate-notifies",
        tokio::time::timeout(Duration::ZERO, notified.as_mut())
            .await
            .is_ok(),
    );
}

#[tokio::test]
async fn slot_replaces_and_expires() {
    const TTL: u64 = 604_800_000;
    let (_backend, _directory, store, port) = start_backend().await;
    let route = "00000000000000000000000000000011";
    let first = "00000000000000000000000000000022";
    let second = "00000000000000000000000000000033";
    check(
        "slot-empty",
        store.get_slot(route, 3, 100).await.unwrap().is_none(),
    );
    store
        .put_slot(route, 3, first, b"\0one", 100)
        .await
        .unwrap();
    check(
        "slot-read",
        store.get_slot(route, 3, 100).await.unwrap() == Some((first.to_owned(), b"\0one".to_vec())),
    );
    store
        .put_slot(route, 3, second, b"two\xff", 200)
        .await
        .unwrap();
    check(
        "slot-replaced",
        store.get_slot(route, 3, 200).await.unwrap()
            == Some((second.to_owned(), b"two\xff".to_vec())),
    );
    check(
        "slot-live-before-deadline",
        store.get_slot(route, 3, 199 + TTL).await.unwrap().is_some(),
    );
    check(
        "slot-expired-at-deadline",
        store.get_slot(route, 3, 200 + TTL).await.unwrap().is_none(),
    );
    let mut conn = redis::Client::open(format!("redis://127.0.0.1:{port}/"))
        .unwrap()
        .get_multiplexed_async_connection()
        .await
        .unwrap();
    let ttl: i64 = redis::cmd("PTTL")
        .arg(format!("straps-relay:v1:slot:{route}:3"))
        .query_async(&mut conn)
        .await
        .unwrap();
    check(
        "slot-key-expiry",
        ttl as u64 > TTL - 60_000 && ttl as u64 <= TTL,
    );
    for (name, value) in [
        ("slot-invalid-short", b"0".to_vec()),
        (
            "slot-invalid-stamp",
            format!("{:020}{first}x", 0)
                .replacen('0', "a", 1)
                .into_bytes(),
        ),
        (
            "slot-invalid-id",
            format!("{:020}{}x", u64::MAX, "G".repeat(32)).into_bytes(),
        ),
        (
            "slot-invalid-upper-id",
            format!("{:020}{}x", u64::MAX, "A".repeat(32)).into_bytes(),
        ),
        (
            "slot-invalid-empty-payload",
            format!("{:020}{first}", u64::MAX).into_bytes(),
        ),
    ] {
        let _: () = redis::cmd("SET")
            .arg(format!("straps-relay:v1:slot:{route}:3"))
            .arg(value)
            .query_async(&mut conn)
            .await
            .unwrap();
        check(name, store.get_slot(route, 3, 100).await.is_err());
    }
    check(
        "slot-oversize",
        crate::store::decode_slot(
            [
                format!("{:020}{first}", u64::MAX).into_bytes(),
                vec![0; 64 * 1024 + 1],
            ]
            .concat(),
            0,
        )
        .is_err(),
    );
    check(
        "slot-max-size",
        crate::store::decode_slot(
            [
                format!("{:020}{first}", u64::MAX).into_bytes(),
                vec![0; 64 * 1024],
            ]
            .concat(),
            0,
        )
        .is_ok_and(|value| value.is_some()),
    );
}

#[tokio::test]
async fn slot_listing_reports_id_and_age_until_expiry() {
    const TTL: u64 = 604_800_000;
    let (_backend, _directory, store, _port) = start_backend().await;
    let route = "00000000000000000000000000000011";
    let first = "00000000000000000000000000000022";
    let second = "00000000000000000000000000000033";
    check(
        "slot-list-empty",
        store.list_slots(route, 100).await.unwrap().is_empty(),
    );
    store.put_slot(route, 0, first, b"a", 1_000).await.unwrap();
    store
        .put_slot(route, 15, second, b"b", 5_000)
        .await
        .unwrap();
    let entry = |n, id: &str, age| crate::store::SlotEntry {
        n,
        id: id.to_owned(),
        age,
    };
    check(
        "slot-list-entries",
        store.list_slots(route, 8_999).await.unwrap()
            == vec![entry(0, first, 7), entry(15, second, 3)],
    );
    store.put_slot(route, 0, first, b"a", 8_000).await.unwrap();
    check(
        "slot-list-touch-resets-age",
        store.list_slots(route, 9_000).await.unwrap()[0] == entry(0, first, 1),
    );
    check(
        "slot-list-drops-expired",
        store.list_slots(route, 5_000 + TTL).await.unwrap()
            == vec![entry(0, first, (TTL - 3_000) / 1000)],
    );
    check(
        "slot-other-number-empty",
        store.get_slot(route, 1, 9_000).await.unwrap().is_none(),
    );
}

#[tokio::test]
async fn peek_many_and_ack_through() {
    let (_backend, _directory, store, _port) = start_backend().await;
    let route = "00000000000000000000000000000011";
    let ids: Vec<String> = (1..=4).map(|n| format!("{n:032x}")).collect();
    let tokens: Vec<String> = (1..=4).map(|n| format!("{:032x}", n + 16)).collect();
    check(
        "peek-many-empty",
        store
            .apply(route, Operation::PeekMany(32), 100)
            .await
            .unwrap()
            == Outcome::Empty,
    );
    for (id, token) in ids.iter().zip(&tokens) {
        store
            .apply(
                route,
                Operation::Put {
                    id,
                    token,
                    payload: id.as_bytes(),
                },
                100,
            )
            .await
            .unwrap();
    }
    let read = |limit| {
        let store = store.clone();
        async move {
            match store
                .apply(route, Operation::PeekMany(limit), 100)
                .await
                .unwrap()
            {
                Outcome::Messages(frames) => frames
                    .into_iter()
                    .map(|frame| (frame.id, frame.token, frame.payload))
                    .collect::<Vec<_>>(),
                other => panic!("unexpected {other:?}"),
            }
        }
    };
    let expected = |range: std::ops::Range<usize>| {
        range
            .map(|n| {
                (
                    ids[n].clone(),
                    tokens[n].clone(),
                    ids[n].clone().into_bytes(),
                )
            })
            .collect::<Vec<_>>()
    };
    check("peek-many-all", read(32).await == expected(0..4));
    check("peek-many-limit", read(2).await == expected(0..2));
    check(
        "peek-many-rejects-33",
        store
            .apply(route, Operation::PeekMany(33), 100)
            .await
            .is_err(),
    );
    check(
        "ack-through-third",
        store
            .apply(route, Operation::Ack(&tokens[2]), 100)
            .await
            .unwrap()
            == Outcome::Acknowledged,
    );
    check(
        "ack-through-leaves-fourth",
        read(32).await == expected(3..4),
    );
    check(
        "ack-removed-token-missing",
        store
            .apply(route, Operation::Ack(&tokens[0]), 100)
            .await
            .unwrap()
            == Outcome::Missing,
    );
    check("ack-missing-keeps-queue", read(32).await == expected(3..4));
}
