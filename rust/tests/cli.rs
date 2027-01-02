use fs2::FileExt;
use std::{
    fs::{self, OpenOptions},
    io::Write,
    os::unix::fs::OpenOptionsExt,
    process::{Command, Stdio},
    thread,
    time::Duration,
};

#[test]
fn process_lock_and_command_contract() {
    let (temp, bin, state) = temp_state("process");
    let pairings = provision(bin, &state, "https://example.com");
    assert!(!state.exists());
    init(bin, &state, &pairings["editor"]);
    let lock = state_lock(&state);
    lock.lock_exclusive().unwrap();
    let mut inbox = Command::new(bin)
        .arg("--state")
        .arg(&state)
        .arg("inbox")
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    thread::sleep(Duration::from_millis(150));
    assert!(inbox.try_wait().unwrap().is_none());
    lock.unlock().unwrap();
    let output = inbox.wait_with_output().unwrap();
    assert!(output.status.success());
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&output.stdout).unwrap(),
        serde_json::json!([])
    );
    let output = Command::new(bin)
        .arg("--state")
        .arg(&state)
        .args(["inbox", "0016"])
        .output()
        .unwrap();
    assert!(output.status.success());
    assert_eq!(output.stdout, b"[]\n");
    for args in [
        ["inbox", "-1"],
        ["receive", "0"],
        ["retry", "0"],
        ["sync", "0"],
        ["wait", "8"],
    ] {
        let output = Command::new(bin)
            .arg("--state")
            .arg(&state)
            .args(args)
            .output()
            .unwrap();
        assert!(!output.status.success());
        assert!(output.stdout.is_empty());
        let expected = if args[0] == "inbox" {
            "inbox offset"
        } else {
            "unexpected arguments"
        };
        assert!(String::from_utf8_lossy(&output.stderr).contains(expected));
    }
    let mut retry = Command::new(bin)
        .arg("--state")
        .arg(&state)
        .arg("retry")
        .stdin(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    retry.stdin.take().unwrap().write_all(b"\n").unwrap();
    let output = retry.wait_with_output().unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("retry requires empty stdin"));
    let run = |args: &[&str], stdin: &[u8]| {
        let mut child = Command::new(bin)
            .arg("--state")
            .arg(&state)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(stdin).unwrap();
        let output = child.wait_with_output().unwrap();
        (
            output.status.code(),
            String::from_utf8(output.stdout).unwrap(),
            String::from_utf8(output.stderr).unwrap(),
        )
    };
    for command in ["send-tracked", "send-mirror", "retry-mirror", "latest"] {
        let (code, stdout, stderr) = run(&[command], b"");
        assert!(
            code == Some(1) && stdout.is_empty() && stderr.contains("unknown command"),
            "{command}"
        );
    }
    for args in [
        &["reply"][..],
        &["reply", "x"],
        &["reply", &"a".repeat(32), "extra"],
    ] {
        let (code, stdout, stderr) = run(args, b"");
        assert!(
            code == Some(1) && stdout.is_empty() && stderr.contains("reply requires one"),
            "{args:?}"
        );
    }
    let (code, stdout, _) = run(&["reply", &"a".repeat(32)], b"");
    assert_eq!(code, Some(0));
    assert_eq!(stdout, "null\n");
    let oversize = vec![b' '; 1024 * 1024 + 1];
    for (name, stdin) in [
        ("empty array", &b"[]"[..]),
        ("not JSON", b"[{"),
        ("not UTF-8", b"[{\"type\":\"note\",\"body\":{\"text\":\"\xff\"}}]"),
        ("role", b"[{\"type\":\"note.reply\",\"body\":{\"text\":\"x\",\"reply\":\"00000000000000000000000000000001\"}}]"),
        ("note with thread", b"[{\"type\":\"note\",\"thread\":\"00000000000000000000000000000001\",\"body\":{\"text\":\"x\"}}]"),
        ("over 1 MiB", &oversize),
    ] {
        let (code, stdout, stderr) = run(&["send"], stdin);
        assert!(
            code == Some(2) && stdout.is_empty() && !stderr.is_empty(),
            "{name}: {code:?} {stderr}"
        );
    }
    let (code, stdout, stderr) = run(&["sync"], &oversize);
    assert!(
        code == Some(1) && stdout.is_empty() && stderr.contains("stdin exceeds 1 MiB"),
        "{code:?} {stderr}"
    );
    let (code, _, stderr) = run(&["sync"], b"{}");
    assert!(code == Some(1) && !stderr.is_empty(), "{code:?} {stderr}");
    let saved: serde_json::Value =
        serde_json::from_slice(&fs::read(state.join("state.json")).unwrap()).unwrap();
    assert_eq!(saved["version"], 6);
    assert_eq!(saved["reservations"], 0);
    assert_eq!(saved["pending"], serde_json::json!([]));
    let (code, stdout, stderr) = run(&["retry"], b"");
    assert_eq!(code, Some(0), "{stderr}");
    assert_eq!(stdout, "{\"status\":\"sent\",\"pending\":0}\n");
    fs::remove_dir_all(temp).unwrap();
}

use std::os::unix::fs::DirBuilderExt;

#[cfg(target_os = "linux")]
fn poll_until<T>(deadline: std::time::Instant, mut ready: impl FnMut() -> Option<T>) -> Option<T> {
    loop {
        if let Some(value) = ready() {
            return Some(value);
        }
        if std::time::Instant::now() >= deadline {
            return None;
        }
        thread::sleep(Duration::from_millis(20));
    }
}

#[cfg(target_os = "linux")]
fn blocked_in_flock(pid: u32) -> Option<()> {
    let pid = format!(" {pid} ");
    let locks = fs::read_to_string("/proc/locks").expect("read /proc/locks");
    locks
        .lines()
        .any(|line| line.contains("->") && line.contains("FLOCK") && line.contains(&pid))
        .then_some(())
}

fn temp_state(tag: &str) -> (std::path::PathBuf, &'static str, std::path::PathBuf) {
    let temp = std::env::temp_dir().join(format!("straps-cli-{tag}-{}", std::process::id()));
    fs::DirBuilder::new().mode(0o700).create(&temp).unwrap();
    let state = temp.join("state");
    (temp, env!("CARGO_BIN_EXE_straps-message-client"), state)
}

fn provision(bin: &str, state: &std::path::Path, origin: &str) -> serde_json::Value {
    let output = Command::new(bin)
        .arg("--state")
        .arg(state)
        .args(["provision", origin, "127.0.0.1:8080"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

fn init(bin: &str, state: &std::path::Path, pairing: &serde_json::Value) {
    let mut child = Command::new(bin)
        .arg("--state")
        .arg(state)
        .arg("init")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(serde_json::to_string(pairing).unwrap().as_bytes())
        .unwrap();
    assert!(child.wait_with_output().unwrap().status.success());
}

fn state_lock(state: &std::path::Path) -> fs::File {
    OpenOptions::new()
        .read(true)
        .write(true)
        .mode(0o600)
        .open(state.join("lock"))
        .unwrap()
}

#[test]
fn wait_refuses_uninitialized_state() {
    let (temp, bin, state) = temp_state("wait-uninitialized");
    let output = Command::new(bin)
        .arg("--state")
        .arg(&state)
        .arg("wait")
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    assert!(String::from_utf8_lossy(&output.stderr).contains("No such file or directory"));
    fs::remove_dir_all(temp).unwrap();
}

#[cfg(target_os = "linux")]
#[test]
fn wait_releases_state_lock_while_waiting() {
    let (temp, bin, state) = temp_state("wait-lock");
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let origin = format!("https://127.0.0.1:{port}");
    init(bin, &state, &provision(bin, &state, &origin)["editor"]);
    let lock = state_lock(&state);
    lock.lock_exclusive().unwrap();
    let mut child = Command::new(bin)
        .arg("--state")
        .arg(&state)
        .arg("wait")
        .env_remove("SSL_CERT_FILE")
        .env_remove("HTTPS_PROXY")
        .env_remove("https_proxy")
        .env_remove("HTTP_PROXY")
        .env_remove("http_proxy")
        .env_remove("ALL_PROXY")
        .env_remove("all_proxy")
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    listener.set_nonblocking(true).unwrap();
    let waiting = poll_until(std::time::Instant::now() + Duration::from_secs(10), || {
        blocked_in_flock(child.id())
    })
    .is_some();
    let early = listener.accept().ok().map(|(connection, _)| connection);
    let blocked = waiting && early.is_none();
    lock.unlock().unwrap();
    let connection = early.or_else(|| {
        poll_until(std::time::Instant::now() + Duration::from_secs(10), || {
            listener.accept().ok().map(|(connection, _)| connection)
        })
    });
    let unlocked = lock.try_lock_exclusive().is_ok();
    let running = child.try_wait().unwrap().is_none();
    let _ = child.kill();
    let stderr = String::from_utf8_lossy(&child.wait_with_output().unwrap().stderr).into_owned();
    fs::remove_dir_all(temp).unwrap();
    assert!(connection.is_some(), "wait never connected: {stderr}");
    assert!(blocked, "{stderr}");
    assert!(unlocked, "{stderr}");
    assert!(running, "{stderr}");
}

#[test]
fn sync_reports_the_live_period_and_live_runs() {
    let (temp, bin, state) = temp_state("live");
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let origin = format!(
        "https://127.0.0.1:{}",
        listener.local_addr().unwrap().port()
    );
    init(bin, &state, &provision(bin, &state, &origin)["editor"]);
    let lease = state.join("live-lease");
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&lease)
        .unwrap()
        .write_all((now + 59_000).to_string().as_bytes())
        .unwrap();
    let start = |command: &str| {
        Command::new(bin)
            .arg("--state")
            .arg(&state)
            .arg(command)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap()
    };
    let result = |child: std::process::Child| {
        let output = child.wait_with_output().unwrap();
        serde_json::from_slice::<serde_json::Value>(&output.stdout).unwrap()
    };
    listener.set_nonblocking(true).unwrap();
    let refuse_until_exit = |child: &mut std::process::Child, connected: &dyn Fn()| {
        let deadline = std::time::Instant::now() + Duration::from_secs(50);
        while child.try_wait().unwrap().is_none() && std::time::Instant::now() < deadline {
            if listener.accept().is_ok() {
                connected();
            }
            thread::sleep(Duration::from_millis(10));
        }
    };
    let input =
        serde_json::json!({"instance": "a".repeat(32), "pid": std::process::id(), "sessions": []});
    let mut sync = start("sync");
    sync.stdin
        .take()
        .unwrap()
        .write_all(input.to_string().as_bytes())
        .unwrap();
    refuse_until_exit(&mut sync, &|| ());
    let synced = result(sync);
    let mut live = start("live");
    let open = live.stdin.take();
    refuse_until_exit(&mut live, &|| {
        let _ = fs::remove_file(&lease);
    });
    drop(open);
    let live = result(live);
    fs::remove_dir_all(temp).unwrap();
    assert_eq!(synced["slots"], "failed", "{synced}");
    assert!(
        synced["live_ms"]
            .as_u64()
            .is_some_and(|left| (1..=59_000).contains(&left)),
        "{synced}"
    );
    assert_eq!(live["status"], "failed", "{live}");
}
