# Straps relay

Run `straps-relay` to queue encrypted messages between a Straps editor and the phone apps while either is offline. Clients authenticate each other's keys through a pairing code or outside the relay, and encrypt before upload. Neither the Rust service nor Apache Kvrocks receives message keys. The service accepts encrypted bytes that it does not parse and cannot detect a plaintext upload.

The relay is part of [straps-messaging](../README.md). For the order of the whole setup (helper, relay, Android app, pairing), follow [Get started](../README.md#get-started). Requirements: a Linux host (the flake builds for `x86_64-linux` and `aarch64-linux`), a public DNS name, and an HTTPS proxy in front of the relay.

## Deploy on NixOS

Add the repository's root flake to the host flake's inputs and lock the revision. For a private checkout, give the deployment machine access to the repository. The relay host that receives the deployment does not need repository credentials.

```nix
inputs.straps-messaging.url = "github:ducharmemp/straps-messaging";
```

Add the module to the `modules` list of the host's `nixpkgs.lib.nixosSystem` call, where `inputs` holds the host flake's inputs:

```nix
modules = [
  inputs.straps-messaging.nixosModules.default
  {
    services.straps-relay.enable = true;
    services.straps-relay.adminOrigin = "https://relay.example.org";
  }
];
```

The module also runs a dedicated Kvrocks instance (`straps-relay-kvrocks.service`, data in `/var/lib/straps-relay-kvrocks`); do not set one up yourself.

`adminOrigin` turns on phone approval and the pairing slots; [Get started](../README.md#get-started) needs it for code pairing. Omit it only for a relay whose pairs you all provision manually. [Approve a pair from a phone](#approve-a-pair-from-a-phone) describes the option. Install the `relay` object from the [first pair's provisioning output](../README.md#provision-the-first-pair) (or from [manual provisioning](#provision-a-pair-manually)) as `/etc/straps-relay/relay.json`, owned by `root` with mode `0600`. Set `services.straps-relay.configFile` to an absolute runtime path to use a different location. Keep the JSON out of Nix source and the store. Its `listen` address must use loopback.

Activate the NixOS configuration through the host's deployment command. **On a new database, run initialization once.** Verify that both units start and that an authenticated read of an empty mailbox returns `204`:

```sh
sudo systemctl start straps-relay-init.service
sudo systemctl restart straps-relay.service
systemctl is-active straps-relay-kvrocks.service
systemctl is-active straps-relay.service
```

Check the empty mailbox from the machine that holds the private provisioning output `provision.json`, in bash. Over loopback, forward the port first with `ssh -L 8080:127.0.0.1:8080 <relay host>`; once the proxy runs, use the HTTPS origin instead of `http://127.0.0.1:8080`. The command prints `204`:

```sh
curl -s -o /dev/null -w '%{http_code}\n' \
  -H @<(jq -r '"Authorization: Bearer " + .editor.receive.token' provision.json) \
  "http://127.0.0.1:8080/v1/mailboxes/$(jq -r .editor.receive.route provision.json)"
```

The `-H @<(...)` form keeps the bearer token out of the command line. Follow the [HTTPS proxy requirements](#https-proxy) for remote clients. The module does not open a firewall port or configure a proxy.

Back up `/var/lib/straps-relay-kvrocks` and the relay JSON through a private backup process. See [registry upgrades and recovery](#registry-upgrades-and-recovery) before upgrading or restoring. Restart `straps-relay.service` after replacing the JSON or recovering a lost Kvrocks connection. Keep the existing static routes when editing the config. Do not rerun initialization on an existing database.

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

From `relay/` in the messaging repository, build with `cargo build --locked`, which needs the Rust toolchain (`cargo`). Start against an empty Kvrocks instance and run:

```sh
export STRAPS_RELAY_KVROCKS_URL=redis://127.0.0.1:6666/
./target/debug/straps-relay init relay.json
./target/debug/straps-relay serve relay.json
```

Run `init` once. Inspect the exit status before serving. In a second terminal, send an authenticated `GET /v1/mailboxes/{route}` with the receive credential over loopback, using the `curl` command in [Deploy on NixOS](#deploy-on-nixos). An unused mailbox returns `204` and `Cache-Control: no-store`. The relay refuses to serve if the registry is missing or if the config omits or remaps a registered static route. Restart with updated static digests to rotate static credentials. Never assign a registered pair or route to a different client. The service has no route retirement command. Restart the relay after restoring a lost Kvrocks connection.

## Approve a pair from a phone

Phone approval lets a relay operator add a pair to a running relay. Manual static configuration remains available. The admin page uses a passkey through WebAuthn (the Web Authentication API) to approve routes. The pairing slots that `straps-message-client pair` uses need the admin page, because code-paired routes are approved there.

### Enable phone approval on NixOS

1. Set `services.straps-relay.adminOrigin = "https://relay.example.org";` to the fixed public HTTPS origin served by your trusted proxy. Use the origin only, without `/admin/`. The admin origin must equal the mailbox origin that clients use, because the app opens `<pairing origin>/admin/`. The default is `null`, which leaves the admin page, control socket and pairing slots disabled.
2. Setting `adminOrigin` also enables the pairing slots. Set `services.straps-relay.pairing.enable = false` to keep them off. The module refuses `pairing.enable` without `adminOrigin`. The NixOS service manages its runtime directory.
3. Verify the slots on the loopback listener and through the proxy (replace `127.0.0.1:8080` with your `listen` address): run `curl -s -o /dev/null -w '%{http_code}\n' -X PUT http://127.0.0.1:8080/v1/pairing/00000000000000000000000000000000/1`, then the same command with `https://relay.example.org`. Expect `415` from both when the slots are enabled and `404` from both when they are disabled. A `415` on loopback with a `404` through the proxy means the proxy does not forward `/v1/pairing/`. Any other status through the proxy means the proxy rejected the request itself; fix the proxy before pairing.
4. When the slots are enabled, check that the proxy passes the `Slot-Expires-In` response header: run `head -c 33 /dev/zero | curl -s -D - -o /dev/null -X PUT -H 'Content-Type: application/octet-stream' --data-binary @- https://relay.example.org/v1/pairing/$(openssl rand -hex 16)/1` and expect `201` with a `slot-expires-in` header. Without that header every pairing fails right after the code appears. The check holds one of the 16 slots for 300 seconds.
5. Check that the proxy serves the admin page: `curl -s -o /dev/null -w '%{http_code}\n' https://relay.example.org/admin/` prints `200`.

### Enable phone approval without the module

1. Set `STRAPS_RELAY_ADMIN_ORIGIN` for `serve` to the public HTTPS origin, and create `/run/straps-relay-admin` at each boot with mode `0700` and the relay service account as owner.
2. Set `STRAPS_RELAY_PAIRING=1` for `serve` to enable the slots, or leave the variable unset to disable them. Any other value stops the relay before it contacts Kvrocks. The relay accepts `STRAPS_RELAY_PAIRING=1` without an admin origin, but code-paired routes then have no page to approve them, so set both.
3. Verify the slots and the admin page with the `curl` commands of [Enable phone approval on NixOS](#enable-phone-approval-on-nixos) steps 3 to 5.

The steps below run `sudo straps-relay`, the command the NixOS module installs. Without the module, run the binary you built instead, for example `sudo ./target/debug/straps-relay start-pair` from `relay/`.

If a standalone restart reports `cannot bind admin control socket`, stop the relay, verify no relay process is running, and remove the stale `control.sock` from that directory before starting the relay.

### Enroll the approver once

1. On the relay host, run `sudo straps-relay start-pair`. The command contacts the running relay over `/run/straps-relay-admin/control.sock`. Keep the nine-digit enrollment code private. It expires after 120 seconds and allows at most five attempts.
2. On the phone, open `/admin/` at the configured origin (for example, `https://relay.example.org/admin/`). Check the origin, enter the code, and follow the browser's WebAuthn prompt to register the approver. The relay does not receive the authenticator's private key.
3. Verify that the page shows `Approver enrolled.` If it shows `Enrollment did not complete`, run `sudo straps-relay start-pair` again for a new code.

A synced passkey can work on other devices in the same account. The passkey verifies the user for the configured relay origin. Trust the browser, the page served by that origin, and the TLS proxy to present the same routes they submit.

### Approve each new machine

Skip enrollment once the phone holds the approver credential. The phone needs no new enrollment code or host login.

After a code pairing, select **Approve on relay** in the Android app. The browser opens `/admin/#routes=…`; the page removes the fragment from the address bar, hides the route paste box, and opens the review of the two routes. The paste box returns after **Cancel review** or after an approval attempt. The link carries no label, and the page rejects links with any other member, so a link sender cannot place text on the page.

The app copies the check value to the clipboard when you select **Approve on relay**; paste it into the **Check value** field, or type the value the Android app shows. The page hides the pair ID and keeps approval disabled until the typed value matches the routes. Paste the check value only right after you select **Approve on relay** in the Android app. Otherwise read it from the app or from your own `provision` output, never from a message: anyone can send an approval link, and a sender can include the check value of their own routes. The fragment enters browser history before the page removes it; route IDs and digests are not secrets.

Once the value matches, the page shows the pair ID: approve only if it equals the pair ID that the Android app and the machine's `pair` output show. Verify activation from the machine: run `echo '[{"type":"note","body":{"text":"paired"}}]' | straps-message-client --state "$state" send`, where `$state` is the helper's state directory, expect a line that starts with `{"status":"sent"`, and expect the message under the machine's label after **Refresh inbox** on the phone.

A `409` approval failure means the relay holds different routes for that pair, a route ID belongs to another pair, or the relay is at its pair limit; approving the same routes again fails the same way.

To approve a manually provisioned pair, follow [Provision a pair manually](#provision-a-pair-manually).

The relay stores approved routes in Kvrocks. They take effect without a restart and survive restarts without entries in the static JSON. To revoke a lost or unwanted approver, run `sudo straps-relay revoke-approver` on the relay host. Revocation prevents further approvals with that credential. It does not disable existing channels or revoke their send and receive credentials.

## Provision a pair manually

Provision a pair by hand to add it without the pairing slots. `$state` is the helper's state directory from [Install the helper](../README.md#install-the-helper). The [helper README](../rust/README.md#secret-handling-and-durable-state) lists the rules for handling the secret output.

1. In a new private directory, run `straps-message-client --state "$state" provision https://relay.example.org 127.0.0.1:8080` with standard output redirected into a new private file (`umask 077`). The output contains secret `editor` and `app` objects, a `relay` object containing bearer digests, and a `check` value for phone approval. Do not paste the file into a transcript. Separate the objects without printing them to a terminal.
2. Register the pair's two routes in one of two ways:
   - **Manual configuration:** On a new relay, install only the `relay` object as the static config. On an existing relay, append the two routes to the config, keep all existing static routes, and restart the service. See [Deploy on NixOS](#deploy-on-nixos).
   - **Phone approval:** On a running relay with phone approval enabled and an enrolled approver (see [Approve a pair from a phone](#approve-a-pair-from-a-phone)), register the pair without editing the config. On the trusted provisioning machine, extract the bare two-route array from the private provisioning output: `jq '.relay.routes' provision.json > routes.json`. Transfer only that array to the phone over an authenticated channel and enter it on the admin page. **Never paste or submit the whole provisioning output, an `app` or `editor` bundle, raw bearer tokens, or message keys to the page or the relay.**
3. For phone approval, select **Review routes** and type the `check` value from the trusted provisioning output, never a value from a message. The page reveals the pair ID and enables approval only when the value matches the pasted routes. Provisioning output from a client older than the pairing release has no `check` member; provision that pair again with the current client. Compare the full pair ID, both route IDs and directions, and each route's full `send_sha256` and `receive_sha256` digests on the page with the original values on the trusted machine. If any value differs, stop. Otherwise approve with the enrolled authenticator.
4. Pass the `editor` object on stdin to `straps-message-client --state "$state" init`. Transfer the `app` object through an authenticated, confidential channel. Import it on Android with the document picker and confirm the origin and pair ID. Remove the secret transfer copies after import.
5. Verify activation by reading the new pair's empty mailbox with its receive credential, using the `curl` command in [Deploy on NixOS](#deploy-on-nixos); expect `204`.

Never reimport an old bundle after losing or restoring state; provision a fresh pair. The clients cannot detect reuse after total local state loss.

## Registry upgrades and recovery

Upgrading a NixOS relay that sets `adminOrigin` to the pairing release enables the unauthenticated pairing slots under `/v1/pairing/` (16 slots, 4 KiB per message, in memory). Set `services.straps-relay.pairing.enable = false` before upgrading to keep them off. After the upgrade, run the probes in [Enable phone approval on NixOS](#enable-phone-approval-on-nixos) step 3: `404` means the slots stayed off and `415` means they are on. Before upgrading an existing relay, back up its Kvrocks data and matching static JSON. Use the existing static route set, without adding pairs, for the first start against the existing database. Add new pairs after migration. **Do not downgrade the relay binary after registry migration.** The pairing release does not change the Kvrocks format, so downgrading from it to the release before it keeps the registry readable; the older relay answers `404` under `/v1/pairing/` and serves the older admin page without the check value. That page ignores the app's approval link, so approve code pairs finished before the downgrade after upgrading again, or pair them again.

Relays before the v6 release have no slot routes: they answer `405` to `GET /v1/mailboxes/{route}/slots` and `404` to `PUT` and `GET` on `/v1/mailboxes/{route}/slots/{n}`; the helper then reports the slots as unsupported and retries hourly, and the phone shows no session status. The v6 relay has no `/latest` route, and the `straps-relay:v1:latest:` keys of an earlier relay stay in Kvrocks until their seven-day expiry; the v6 relay ignores them. To check that a relay supports slots, run `curl -s -o /dev/null -w '%{http_code}\n' https://relay.example.org/v1/mailboxes/00000000000000000000000000000000/slots/0` against the HTTPS origin, then the same command with `-X PUT`, then the first command with `/slots` in place of `/slots/0`: `401` from all three means the relay and proxy pass the slot routes, `404` or `405` means the relay is older, and any other status means the proxy rejects that request.

Relays before the waiting-read release ignore query strings on mailbox reads. The v6 relay answers `400` to any mailbox read query other than `wait=1` to `wait=8`, `max=1` to `max=32`, and `max=N&wait=S` with those ranges and that order; the helper and the apps send none other. A relay before the v6 release answers `400` to a `max` query, and the v6 helper and apps cannot receive through it. To check that a relay supports waiting, run the empty-mailbox `curl` command in [Deploy on NixOS](#deploy-on-nixos) with `?wait=2` appended to the URL and `-w '%{http_code} %{time_total}\n'`, against an empty mailbox no editor is watching. A relay that supports waiting prints `204` after about 2 seconds; an older relay prints `204` at once. `200` means a message is queued, so the mailbox is not empty: receive it on the editor machine with `straps-message-client receive` and run the check again. `503` means 8 waiting reads are open on the route or 64 on the relay: close Neovim on the editor machine and run the check again. Run it through the HTTPS origin as well to check that the proxy passes the query string. To check batch reads, run the same command with `?max=1`: `204` means the relay supports them and `400` means it is older. On a paired editor machine without `provision.json`, use the check in the main README's [Upgrading](../README.md#upgrading) section, which reads the pairing from the helper's state.

A backup records the approver and dynamic routes as they existed at backup time. Restoring an older backup can reinstate a revoked approver and lose pairs approved since the backup. Keep the relay inaccessible to remote clients during recovery. Check the restored registry and revoke any approver whose current authority you cannot confirm before reopening access.

## Compromised pairs

When anyone other than the pair's two devices may hold one of the pair's keys, provision a fresh pair with new routes and keys; [Trust and key use](../PROTOCOL.md#trust-and-key-use) states what the clients must do. Then contain the old pair:

- **Pair in the static config:** rotate the old relay credentials and keep the old routes in the registry.
- **Phone-approved pair:** the relay has no command that rotates or retires its credentials. Deny both old mailbox paths at the proxy and restrict direct access to the listener, or stop the relay until you can migrate. Revoking the approver alone leaves mailbox access intact.

If the 64-route registry is full, stop provisioning until you can migrate or retire routes. This README gives no migration procedure.

## HTTPS proxy

Put HTTPS in front of the relay's loopback HTTP listener for remote clients. On NixOS, this nginx configuration meets the proxy settings below; it is the configuration that the repository's NixOS tests use, with an ACME (Let's Encrypt) certificate in place of the test certificate. Replace the host name and email address:

```nix
{
  services.nginx = {
    enable = true;
    appendHttpConfig = "access_log off;";
    virtualHosts."relay.example.org" = {
      forceSSL = true;
      enableACME = true;
      locations."/" = {
        proxyPass = "http://127.0.0.1:8080";
        extraConfig = "proxy_set_header Host $host;";
      };
    };
  };
  security.acme.acceptTerms = true;
  security.acme.defaults.email = "admin@example.org";
  networking.firewall.allowedTCPPorts = [ 80 443 ];
}
```

nginx passes response headers, including `Slot-Expires-In` and `Cross-Origin-Opener-Policy`, and caches nothing unless configured to. `access_log off` keeps request paths out of the logs. Verify the proxy with the `curl` probes in [Enable phone approval on NixOS](#enable-phone-approval-on-nixos) steps 3 to 5, and with the waiting read in [Registry upgrades and recovery](#registry-upgrades-and-recovery).

Every proxy must meet these requirements. Pass `/v1/pairing/` requests, `GET` on `/v1/mailboxes/{route}/slots` and `PUT` and `GET` on `/v1/mailboxes/{route}/slots/{n}` through like mailbox requests. The admin page response sends `Cross-Origin-Opener-Policy: same-origin`; do not strip it. Run the proxy and relay on a trusted host or an isolated network where untrusted processes cannot bind the relay's port while it is down. Disable proxy caching. Do not log request or response bodies, authorization headers, or acknowledgment headers. Omit mailbox request paths from access logs if route and message IDs must stay out of logs. Pairing slot paths carry the slot ID, which derives from the pairing code: a log reader can test code guesses offline (infeasible at 128 bits) and can read that slot's public keys and ciphertext for 300 seconds. Omit `/v1/pairing/` paths from access logs if that matters to you. Slot write bodies carry the write secret `W`, so never log request bodies. Pass the `Slot-Expires-In` response header; clients refuse slot replies without it. Do not half-close upstream connections after sending a request: the relay drops a request whose connection reaches end of input before it answers. Close the upstream connection when the client disconnects; the relay frees a waiting read's permits only when that connection closes, and nginx closes it unless `proxy_ignore_client_abort` is on. Pass the query string of mailbox reads unchanged; a proxy that drops `?wait=N` turns each waiting read into a plain read, and the editor's watch stops as if the relay were too old; a proxy that drops `?max=N` turns each batch read into a single-message read, which the helper and the apps cannot parse. Set the proxy's upstream read timeout to at least 15 seconds, because a waiting mailbox read can take up to 10 seconds; nginx's default `proxy_read_timeout` is 60 seconds.

## HTTP protocol

Use `Authorization: Bearer <token>` on each mailbox request. A credential applies to one role on one route. Unauthorized requests return `401`. The relay provides no session discovery; the helper's `sync` command publishes the editor's encrypted sections (the session list, the machine description and extension data) in the slots of its `editor-to-app` route, which only holders of that route's tokens can write or read.

| Operation | Request | Response |
| --- | --- | --- |
| Submit | `POST /v1/mailboxes/{route}/{id}`, `Content-Type: application/octet-stream`, raw ciphertext body, send token | `201` new; `204` identical queued retry; `409` same queued ID with different bytes; `429` mailbox full; `413` body too large |
| Read oldest | `GET /v1/mailboxes/{route}`, receive token; optional query `?wait=N`, `N` from 1 to 8 | `200` with ciphertext and `Message-Id` and `Ack-Token` headers; `204` empty; `400` any other query; `503` relay busy or backend unavailable |
| Read batch | `GET /v1/mailboxes/{route}?max=N` or `?max=N&wait=S`, `N` from 1 to 32, `S` from 1 to 8, receive token | `200` with `Content-Type: application/octet-stream` and a body of frames, oldest first; `204` empty; `400` any other query; `503` relay busy or backend unavailable. Each frame is the message ID (32 ASCII characters), the acknowledgment token (32 ASCII characters), the envelope length (4 bytes, big-endian) and the envelope. The relay stops adding frames before the body passes 1 MiB. |
| Acknowledge | `DELETE /v1/mailboxes/{route}`, receive token and `Ack-Token` header | `204` removed the queue from its head through the message with that token; `404` stale, expired, or no queued message has that token |
| Write slot | `PUT /v1/mailboxes/{route}/slots/{n}`, `n` from 0 to 15 without a leading zero, `Content-Type: application/octet-stream`, `Message-Id` header (32 lowercase hex), raw ciphertext body, send token | `204` stored, replacing any earlier envelope and resetting the slot's age; `400` missing, repeated or malformed `Message-Id`, empty body, or an upload that ended early; `404` other `n`; `413` body over 64 KiB; `415` other content type; `408` body not received within 5 seconds; `503` relay busy or backend unavailable |
| Read slot | `GET /v1/mailboxes/{route}/slots/{n}`, receive token | `200` with ciphertext, `Message-Id` and `Content-Type: application/octet-stream`; `204` nothing stored or expired; `404` other `n`; `503` relay busy or backend unavailable |
| List slots | `GET /v1/mailboxes/{route}/slots`, receive token | `200` with `Content-Type: application/json` and `{"slots":[{"n":0,"id":"<Message-Id>","age":12}]}`: each live slot in ascending `n`, with the whole seconds since its last write by the relay's clock; `503` relay busy or backend unavailable |
| Write pairing message | `PUT /v1/pairing/{slot}/{n}`, `n` from 1 to 5, `Content-Type: application/octet-stream`; body `SHA-256(W) ‖ message` for `n = 1`, otherwise `W ‖ message` | `201` stored; `204` identical rewrite (`n ≥ 2`); `409` slot exists (`n = 1`) or index holds different bytes; `403` wrong `W`; `404` unknown slot, writes closed, slot ID not 32 lowercase hex characters, or `n` outside 1 to 5; `400` empty message, a body of exactly 32 bytes, an `n = 1` body under 32 bytes, or an upload that ended early; `403` an `n ≥ 2` body under 32 bytes; `413` message over 4 KiB; `415` other content type; `429` 16 live slots; `408` body not received within 5 seconds; `503` relay busy (nothing stored; resend) |
| Read pairing message | `GET /v1/pairing/{slot}/{n}` | `200` with the message; `204` not yet written; `404` unknown or expired slot, or malformed slot ID or `n`; `503` relay busy (resend; the relay checks capacity before the slot, so a malformed request can also get `503`) |

Pairing slots need no bearer token. They exist only when pairing is enabled; otherwise both routes return `404`. Responses with status `200`, `201` and `204` for a live slot carry `Slot-Expires-In`, the whole seconds until writes stop, rounded down; after writes stop, reads carry `0`. Error responses omit it. Slots accept writes for 270 seconds and serve reads for 300 seconds after creation, and live only in relay memory, so a restart ends every pairing session. The relay stores each index once and never sees the pairing code. Anyone who can reach the relay can create slots; filling all 16 blocks pairing until slots expire (availability only). The relay serves at most 8 pairing requests at once and holds a request's permit for up to 5 seconds while its body arrives, so slow uploads from anyone can delay pairing; clients resend on `503` until the session ends, and mailbox requests use separate permits.

With `?wait=N`, the relay answers at once when the mailbox holds a message. A batch read with `wait` follows the same rules and counts against the same limits. Otherwise it holds the request until a message arrives on that route or `N` seconds pass, then reads the head once more, so the response arrives within `N` + 2 seconds. A `204` can arrive before `N` seconds when a receive on the same route acknowledged the new message first. When all 32 mailbox request permits are busy as a waiting read reads the mailbox, it treats the mailbox as empty: it waits for a new message on the route or the deadline, then reads once more, and returns `204` if the permits are still busy, even if a message is queued; the next read returns it. The relay holds at most 64 waiting requests, and at most 8 per route; beyond either limit it returns `503`. Any authenticated client can hold waiting requests on the routes it can read, so a client with receive tokens for 8 routes can fill all 64 and make every other pair's waiting reads return `503` until it stops (availability only; plain reads and submits keep working while connection permits remain). Each waiting read also holds one of the 128 connection permits for up to `N` + 2 seconds. Such a client also learns how many waiting reads other pairs hold, which shows when their editors watch. Waiting requests do not count against the 32 concurrent mailbox requests until they read the mailbox. A relay restart that lasts more than about 2 seconds makes each watching editor report errors after its third failed wait in a row, then retry every 30 seconds. The NixOS module restarts a crashed relay after 5 seconds (`RestartSec`), so every crash produces that report, and a message that arrives after the restart can reach a watching editor up to about 30 seconds late.

Use a fresh random 16-byte message ID encoded as 32 lowercase hexadecimal characters for each message. Retry with the same ID and bytes. A slot write differs: each changed section replaces the slot under a new ID, and the helper repeats the saved ID and bytes only to reset the slot's age (a touch). A `503` indicates that the relay could not complete the request or determine the result. If a message has left the queue, retrying its ID can enqueue it again. Use one logical receiver per route: one client state, which can run several waiting requests at once but serializes receive and acknowledge. An acknowledgment removes every message up to the named one, so acknowledge only after saving all of them. Authenticate the route and message ID as part of the encrypted message. Persist duplicate detection and process or save the message before acknowledging. Keep duplicate detection independent of the relay's retention window; the relay can replay or suppress envelopes. The helper and the apps reject a replayed message by its sequence number, which outlives the stored record. Never treat an opaque relay acknowledgment as an instruction or a permission grant.

## Storage and limits

Each mailbox holds up to 64 envelopes and 1 MiB of payload. One envelope can contain 1 to 65,536 bytes. A mailbox refuses new messages when full. Each route also has 16 slots of up to 64 KiB each, stored under `straps-relay:v1:slot:{route}:{n}` with a seven-day expiry from the last write; they do not count against the mailbox limits. The relay checks for expired mailbox entries during requests and attempts a cleanup once per minute. If cleanup fails, expired mailbox entries remain until a request or cleanup succeeds. Kvrocks removes a slot on its own expiry timer, and the relay answers `204` for a slot past its stored deadline and leaves it out of the listing. The retention target is seven days. If the clock moves backward, the relay sets each new mailbox deadline no earlier than the previous live tail's deadline to keep expiration order; a slot write sets its deadline seven days from the relay's clock, and the listed age of a slot is the relay's clock minus the write time, never below 0. A forward clock jump can expire entries sooner. The relay keeps one in-memory wake-up entry per route that has had a waiting read, until it restarts.

The relay and Kvrocks see route and message identifiers, sizes, and timing. The helper's `sync` writes a slot when its section changes: the session list changes when a session opens, closes, changes title or status, or opens or closes a request, so write timing shows that activity. The helper also rewrites the machine slot every 60 seconds while a Neovim syncs and the other slots every 30 minutes, so write timing shows when Neovim runs. While a phone shows the machine's live data, the helper's `live` command writes one more slot every 2 seconds and the phone reads it at the same rate, so write and read timing show when someone views the machine. A longer process list can move that slot to the next size, which shows that session commands run. Each slot holds one of four sizes (1,024, 4,096, 16,384 or 40,960 bytes before encryption), which shows a coarse size of each section, and the slot numbers in use show how many sections the editor publishes. Read timing on the slots shows when the phone checks for changes. Every envelope carries protocol version 6, so the header does not show what an envelope holds; a queued envelope's size does. The relay discards each client's IP address; the HTTPS proxy receives the IP address of every mailbox and pairing request and can log it. Use private storage for Kvrocks logs and backups. Deletion from the queue does not erase copies in logs, backups, or storage awaiting compaction. This service makes no power-loss durability guarantee.

Pairing slots live in relay memory only: at most 16 slots, 5 messages of up to 4 KiB each per slot, about 320 KiB in total, lost on restart. The relay sees slot IDs, message sizes, timing, and whether each message was written; the HTTPS proxy sees client IP addresses.

## Nix

The flake pins Nixpkgs to `332be32d7d0c4a8958a51915e145e99171b16107`, including Apache Kvrocks 2.17.0. It defines a default package, a package check, and a development shell for `x86_64-linux` and `aarch64-linux`. The package build runs tests against disposable Kvrocks instances. The package and development shell do not start runtime services. Without the NixOS module, configure a dedicated Kvrocks instance as described above.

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
