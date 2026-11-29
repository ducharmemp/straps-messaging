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

fn check(name: &str, condition: bool) {
    if std::env::var_os("STRAPS_RELAY_LIST_CHECKS").is_some() {
        eprintln!("relay-check {name}");
    }
    let invert = std::env::var("STRAPS_RELAY_INVERT").as_deref() == Ok(name);
    assert!(condition ^ invert, "check failed: {name}");
}

#[tokio::test]
async fn expiry_and_clock_rollback() {
    const TTL: u64 = 604_800_000;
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
