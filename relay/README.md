# Straps relay

Run `straps-relay` to queue opaque messages between a Straps editor and an app while either is offline. Clients must authenticate each other's keys outside the relay and encrypt before upload. Neither the Rust service nor Apache Kvrocks receives message keys. The service accepts opaque bytes and cannot detect a plaintext upload.

## Configure and run

**Use a dedicated, private, standalone Apache Kvrocks 2.17.0 instance with persistent storage.** Use an operating-system-restricted Unix socket or require Kvrocks authentication on loopback. An unauthenticated loopback connection is suitable only when all local processes are trusted. Keep its data directory private and do not configure eviction or grant other applications write access. Use one relay process per instance. Keep `lua-strict-key-accessing no` and `rocksdb.write_options.disable_wal no`. Disable the Kvrocks slow log with `slowlog-log-slower-than -1`, and do not enable command tracing. Put HTTPS in front of the loopback HTTP listener for remote clients. Run the proxy and relay on a trusted host or an isolated network where untrusted processes cannot bind the relay's port while it is down. Disable proxy caching and do not log request or response bodies, authorization headers, or acknowledgment headers. Omit mailbox request paths from access logs if route and message IDs must stay out of logs.

Create a JSON config with a loopback `listen` address and a `routes` array. Configure two routes per pair, one for each direction. Use random 16-byte values encoded as 32 lowercase hexadecimal characters for the pair and route IDs. For every route generate separate random 32-byte send and receive bearer tokens. Give each client only the tokens for its role. Store the SHA-256 digests of the raw token bytes as 64 lowercase hexadecimal characters in the config. Clients use the token bytes encoded as 64 lowercase hexadecimal characters in the `Authorization` header.

Each route object has five fields:

| Field | Value |
| --- | --- |
| `id` | Unique route ID |
| `pair` | Pair ID shared by the two routes |
| `direction` | `editor-to-app` or `app-to-editor` |
| `send_sha256` | Send token digest |
| `receive_sha256` | Receive token digest |

From `relay/` in the messaging repository, build with `cargo build --locked`. Start against an empty Kvrocks instance and run:

```sh
export STRAPS_RELAY_KVROCKS_URL=redis://127.0.0.1:6666/
./target/debug/straps-relay init relay.json
./target/debug/straps-relay serve relay.json
```

Run `init` once. Inspect the exit status before serving. In a second terminal, send an authenticated `GET /v1/mailboxes/{route}` with the receive credential over loopback. An unused mailbox returns `204` and `Cache-Control: no-store`. The relay refuses to serve if the registry is missing or if the config omits or remaps a registered route. Restart with updated digests to rotate credentials. Never assign a registered pair or route to a different client. The service has no route retirement command. Restart the relay after restoring a lost Kvrocks connection.

## HTTP protocol

Use `Authorization: Bearer <token>` on each request. A credential applies to one role on one route. Unauthorized requests return `401`. The relay provides no session discovery.

| Operation | Request | Response |
| --- | --- | --- |
| Submit | `POST /v1/mailboxes/{route}/{id}`, `Content-Type: application/octet-stream`, raw ciphertext body, send token | `201` new; `204` identical queued retry; `409` same queued ID with different bytes; `429` mailbox full; `413` body too large |
| Read oldest | `GET /v1/mailboxes/{route}`, receive token | `200` with ciphertext and `Message-Id` and `Ack-Token` headers; `204` empty |
| Acknowledge | `DELETE /v1/mailboxes/{route}`, receive token and `Ack-Token` header | `204` removed; `404` stale, expired, or no matching head |

Use a fresh random 16-byte message ID encoded as 32 lowercase hexadecimal characters for each message. Retry with the same ID and bytes. A `503` indicates that the relay could not complete the request or determine the result. If a message has left the queue, retrying its ID can enqueue it again. Use one logical receiver per route. Authenticate the route and message ID as part of the encrypted message. Persist duplicate detection and process or save the message before acknowledging. Keep duplicate detection independent of the relay's retention window; the relay can replay or suppress envelopes. Never treat an opaque relay acknowledgment as an instruction or a permission grant.

## Storage and limits

Each mailbox holds up to 64 envelopes and 1 MiB of payload. One envelope can contain 1 to 65,536 bytes. A mailbox refuses new messages when full. The relay checks for expired entries during requests and attempts a cleanup once per minute. If cleanup fails, expired entries remain until a request or cleanup succeeds. The retention target is seven days. If the clock moves backward, the relay sets each new deadline no earlier than the previous live tail's deadline to keep expiration order. A forward clock jump can expire entries sooner.

The relay and Kvrocks see route and message identifiers, sizes, and timing. Use private storage for Kvrocks logs and backups. Deletion from the queue does not erase copies in logs, backups, or storage awaiting compaction. This service makes no power-loss durability guarantee.

## Nix

The flake pins Nixpkgs to `332be32d7d0c4a8958a51915e145e99171b16107`, including Apache Kvrocks 2.17.0. It defines a default package, a package check, and a development shell for `x86_64-linux` and `aarch64-linux`. The package build runs tests against disposable Kvrocks instances. The package and development shell do not start runtime services; configure a dedicated Kvrocks instance as described above.

From `relay/` in the messaging repository, run:

```sh
nix flake check path:. -L --option sandbox true
nix build path:. --no-link
nix develop path:. -c cargo fmt --check
nix develop path:. -c cargo clippy --locked --all-targets -- -D warnings
```

Run `nix run path:. -- init relay.json` and `nix run path:. -- serve relay.json` against the configured Kvrocks instance. Use `nix develop path:.` for a shell with Cargo, rustc, Clippy, rustfmt, and Kvrocks.

## Development

From `relay/`, run the tests against disposable Kvrocks instances. Put `kvrocks` on `PATH` (or enter `nix develop path:.`) and run:

```sh
cargo fmt --check
cargo test --locked
cargo clippy --locked --all-targets -- -D warnings
cargo build --locked
```
