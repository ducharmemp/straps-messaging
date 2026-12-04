use crate::admin::Admin;
use std::{fs, os::unix::fs::PermissionsExt, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{UnixListener, UnixStream},
    time::timeout,
};

const DIR: &str = "/run/straps-relay-admin";
const SOCKET: &str = "/run/straps-relay-admin/control.sock";

pub fn listen(admin: Admin) -> Result<(), String> {
    let dir = fs::symlink_metadata(DIR).map_err(|_| "missing admin runtime directory")?;
    if !dir.is_dir() || dir.permissions().mode() & 0o777 != 0o700 {
        return Err("admin runtime directory must be private (0700)".into());
    }
    let listener = UnixListener::bind(SOCKET).map_err(|_| "cannot bind admin control socket")?;
    fs::set_permissions(SOCKET, fs::Permissions::from_mode(0o600))
        .map_err(|_| "cannot restrict admin control socket")?;
    tokio::spawn(async move {
        loop {
            let mut stream = match listener.accept().await {
                Ok((stream, _)) => stream,
                Err(_) => {
                    tokio::time::sleep(Duration::from_millis(250)).await;
                    continue;
                }
            };
            if !stream.peer_cred().is_ok_and(|cred| cred.uid() == 0) {
                continue;
            }
            let mut command = [0u8; 1];
            if !matches!(
                timeout(Duration::from_secs(2), stream.read_exact(&mut command)).await,
                Ok(Ok(_))
            ) {
                continue;
            }
            let reply = match command[0] {
                b'p' => admin.start_pair().await,
                b'r' => admin.revoke().await.map(|_| "revoked".to_string()),
                _ => Err("invalid command".into()),
            };
            let text = reply.as_deref().unwrap_or("refused");
            let _ = timeout(Duration::from_secs(2), stream.write_all(text.as_bytes())).await;
        }
    });
    Ok(())
}

pub async fn client(command: &str) -> Result<(), String> {
    let start = command == "start-pair";
    let reply = timeout(Duration::from_secs(15), async {
        let mut stream = UnixStream::connect(SOCKET).await?;
        stream.write_all(if start { b"p" } else { b"r" }).await?;
        let mut buf = Vec::new();
        stream.take(16).read_to_end(&mut buf).await?;
        Ok::<_, std::io::Error>(buf)
    })
    .await
    .map_err(|_| "control request timed out; outcome unknown")?
    .map_err(|_| "cannot use local admin socket; check service and root access")?;
    if start && reply.len() == 9 && reply.iter().all(u8::is_ascii_digit) {
        println!("{}", String::from_utf8_lossy(&reply));
    } else if !start && reply == b"revoked" {
        println!("Approver revoked");
    } else {
        return Err("relay did not confirm the control operation".into());
    }
    Ok(())
}
