# Straps relay

Run `straps-relay` to queue opaque messages between a Straps editor and an app while either is offline. Clients must authenticate each other's keys outside the relay and encrypt before upload. Neither the Rust service nor Apache Kvrocks receives message keys. The service accepts opaque bytes and cannot detect a plaintext upload.

## Deploy on NixOS

Add the repository's root flake to the host flake's inputs and lock the revision. For a private checkout, give the deployment machine access to the repository. The guest does not need repository credentials.

```nix
inputs.straps-messaging.url = "github:ducharmemp/straps-messaging";
```

Add the module to the host's NixOS configuration:

```nix
{
  imports = [ straps-messaging.nixosModules.default ];
  services.straps-relay.enable = true;
}
```

Make `straps-messaging` available from the host flake's inputs when constructing the NixOS configuration. Install the `relay` object from the [pair setup](../README.md#set-up-a-pair) as `/etc/straps-relay/relay.json`, owned by `root` with mode `0600`. Set `services.straps-relay.configFile` to an absolute runtime path to use a different location. Keep the JSON out of Nix source and the store. Its `listen` address must use loopback.

Activate the NixOS configuration through the host's deployment command. **On a new database, run initialization once.** Verify that both units start and that an authenticated read of an empty mailbox returns `204`:

```sh
sudo systemctl start straps-relay-init.service
sudo systemctl restart straps-relay.service
systemctl is-active straps-relay-kvrocks.service
systemctl is-active straps-relay.service
```

Get the receive credential from the client setup and send the authenticated request over loopback as described below. Follow the [HTTPS proxy requirements](#https-proxy) for remote clients. The module does not open a firewall port or configure a proxy.

Back up `/var/lib/straps-relay-kvrocks` and the relay JSON through a private backup process. See [registry upgrades and recovery](#registry-upgrades-and-recovery) before upgrading or restoring. Restart `straps-relay.service` after replacing the JSON or recovering a lost Kvrocks connection. Keep the existing static routes when editing the config. Do not rerun initialization on an existing database.

From the repository root, run `nix flake check path:. -L` to build the relay and run the NixOS VM check.

## Configure and run without the NixOS module

**Use a dedicated, private, standalone Apache Kvrocks 2.17.0 instance with persistent storage.** Use an operating-system-restricted Unix socket or require Kvrocks authentication on loopback. An unauthenticated loopback connection is suitable only when all local processes are trusted. Keep its data directory private and do not configure eviction or grant other applications write access. Use one relay process per instance. Keep `lua-strict-key-accessing no` and `rocksdb.write_options.disable_wal no`. Disable the Kvrocks slow log with `slowlog-log-slower-than -1`, and do not enable command tracing. Follow the [HTTPS proxy requirements](#https-proxy) for remote clients.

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

Run `init` once. Inspect the exit status before serving. In a second terminal, send an authenticated `GET /v1/mailboxes/{route}` with the receive credential over loopback. An unused mailbox returns `204` and `Cache-Control: no-store`. The relay refuses to serve if the registry is missing or if the config omits or remaps a registered static route. Restart with updated static digests to rotate static credentials. Never assign a registered pair or route to a different client. The service has no route retirement command. Restart the relay after restoring a lost Kvrocks connection.

## Approve a pair from a phone

Phone approval lets a relay operator add a pair to a running relay. Manual static configuration remains available. To enable phone approval on NixOS, set `services.straps-relay.adminOrigin = "https://relay.example.org";` to the fixed public HTTPS origin served by your trusted proxy. Use the origin only, without `/admin/`. The default is `null`, which leaves the admin page and control socket disabled. Without the module, set `STRAPS_RELAY_ADMIN_ORIGIN` for `serve` and create `/run/straps-relay-admin` at each boot with mode `0700` and the relay service account as owner. If a standalone restart reports `cannot bind admin control socket`, stop the relay, verify no relay process is running, and remove the stale `control.sock` from that directory before starting the relay. The NixOS service manages its runtime directory.

**Enroll the approver once.**

1. On the relay host, run `sudo straps-relay start-pair`. The command contacts the running relay over `/run/straps-relay-admin/control.sock`. Keep the nine-digit enrollment code private. It expires after 120 seconds and allows at most five attempts.
2. On the phone, open `/admin/` at the configured origin (for example, `https://relay.example.org/admin/`). Check the origin, enter the code, and follow the browser's WebAuthn prompt to register the approver. The relay does not receive the authenticator's private key.
A synced passkey can work on other devices in the same account. The passkey verifies the user for the configured relay origin. Trust the browser, the page served by that origin, and the TLS proxy to present the same routes they submit.

**Approve each new machine remotely.** Skip enrollment once the phone holds the approver credential. No new code or host login is required.

1. On the trusted provisioning machine, extract the bare two-route array from the new pair's private provisioning output: `jq '.relay.routes' provision.json > routes.json`. Transfer only that array to the phone over an authenticated channel and enter it on the admin page. **Never paste the whole provisioning output, an `app` or `editor` bundle, raw bearer tokens, or message keys into the page.**
4. Compare the full pair ID, both route IDs and directions, and each route's full `send_sha256` and `receive_sha256` digests on the page with the original values on the trusted machine. If any value differs, stop. Otherwise approve with the enrolled authenticator. Verify activation by reading a new, empty mailbox with its receive credential; expect `204`.

The relay stores approved routes in Kvrocks. They take effect without a restart and survive restarts without entries in the static JSON. To revoke a lost or unwanted approver, run `sudo straps-relay revoke-approver` on the relay host. Revocation prevents further approvals with that credential. It does not disable existing channels or revoke their send and receive credentials.

## Registry upgrades and recovery

Before upgrading an existing relay, back up its Kvrocks data and matching static JSON. Use the existing static route set, without adding pairs, for the first start against the existing database. Add new pairs after migration. **Do not downgrade the relay binary after registry migration.**

A backup records the approver and dynamic routes as they existed at backup time. Restoring an older backup can reinstate a revoked approver and lose pairs approved since the backup. Keep the relay inaccessible to remote clients during recovery. Check the restored registry and revoke any approver whose current authority you cannot confirm before reopening access.

## HTTPS proxy

Put HTTPS in front of the relay's loopback HTTP listener for remote clients. Run the proxy and relay on a trusted host or an isolated network where untrusted processes cannot bind the relay's port while it is down. Disable proxy caching. Do not log request or response bodies, authorization headers, or acknowledgment headers. Omit mailbox request paths from access logs if route and message IDs must stay out of logs.

## HTTP protocol

Use `Authorization: Bearer <token>` on each mailbox request. A credential applies to one role on one route. Unauthorized requests return `401`. The relay provides no session discovery.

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
