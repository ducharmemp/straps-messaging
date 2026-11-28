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
    let temp = std::env::temp_dir().join(format!("straps-cli-process-{}", std::process::id()));
    fs::DirBuilder::new().mode(0o700).create(&temp).unwrap();
    let bin = env!("CARGO_BIN_EXE_straps-message-protocol");
    let state = temp.join("state");
    let output = Command::new(bin)
        .arg("--state")
        .arg(&state)
        .args(["provision", "https://example.com", "127.0.0.1:8080"])
        .output()
        .unwrap();
    assert!(output.status.success());
    assert!(!state.exists());
    let provision: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let mut child = Command::new(bin)
        .arg("--state")
        .arg(&state)
        .arg("init")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(
            serde_json::to_string(&provision["editor"])
                .unwrap()
                .as_bytes(),
        )
        .unwrap();
    assert!(child.wait_with_output().unwrap().status.success());
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .mode(0o600)
        .open(state.join("lock"))
        .unwrap();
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
    for args in [["inbox", "-1"], ["receive", "0"], ["retry", "0"]] {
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
    fs::remove_dir_all(temp).unwrap();
}

use std::os::unix::fs::DirBuilderExt;
