# Straps Messaging

This repository contains the Straps Neovim plugin, shared message protocol, and relay service. The Android app lives in [straps-messaging-android](https://github.com/ducharmemp/straps-messaging-android).

| Directory | Component |
| --- | --- |
| `plugin/` | Neovim inbox and message composer |
| `relay/` | Opaque message queue service backed by Apache Kvrocks |
| `rust/` | Editor client helper and Rust codec |
| `jvm/` | Kotlin endpoint code shared with Android and JVM tests |
| `fixtures/` | Protocol fixtures and cross-client checks |

## Set up a pair

Build the Rust helper with `cargo build --locked` in `rust/`, using [the pinned build environment](rust/README.md). Run the relay behind HTTPS with a trusted certificate. Choose a new, private editor state directory outside the workspace. Run `straps-message-client --state "$state" provision https://relay.example.org 127.0.0.1:8080` with standard output redirected into a new private file (`umask 077`). The output contains secret `editor` and `app` objects and a `relay` object containing bearer digests. Do not paste the file into a transcript. Separate the three objects without printing them to a terminal.

Install only the `relay` object on the relay host. When adding a pair to an existing relay, append the two new routes to its config and keep the existing registered routes. Configure and start the service using [the relay instructions](relay/README.md). Pass the `editor` object on stdin to `straps-message-client --state "$state" init`. Transfer the `app` object through an authenticated, confidential channel. Import it on Android with the document picker and confirm the origin and pair ID. Remove the secret transfer copies after import. Never reimport an old bundle after losing or restoring state; provision a fresh pair. The clients cannot detect reuse after total local state loss.

Add `plugin/` to Neovim's runtime path and call `require('straps_messenger').setup({ helper = '/absolute/path/to/straps-message-client', state = '/absolute/path/to/state' })`. Fetch the next relay envelope with `:MessengerReceive`. Reopen saved messages with `:MessengerInbox` or use `:MessengerInbox 16` for the next page. Open a composer with `:MessengerDraft` or `:MessengerReply <message-id>`. Use `:MessengerSend` to review and approve the outgoing text. See [the Android build instructions](https://github.com/ducharmemp/straps-messaging-android#toolchain) and [the Kotlin endpoint instructions](jvm/README.md) for the JVM launcher.

## Message protocol v1

Use the Rust and Kotlin reference codecs to verify encrypted envelopes for the Neovim and Android clients. The relay accepts the compact envelope as an opaque HTTP body. The codecs do not connect to the relay, provision keys, or track received messages.

## Envelope

Use [JWE Compact Serialization (RFC 7516)](https://www.rfc-editor.org/rfc/rfc7516), with `alg=dir` and `enc=A256GCM`. The body is ASCII and contains five dot-separated segments: protected header, encrypted key, initialization vector, ciphertext, and authentication tag. The encrypted-key segment is empty. The other segments use canonical unpadded base64url. Use a 12-byte random initialization vector and 16-byte tag. Authenticate the encoded protected header as JWE additional authenticated data.

The protected header is a UTF-8 JSON object with exactly the following members. All values are strings except `v`, which is the JSON integer `1`.

| Member | Value |
| --- | --- |
| `alg` | `dir` |
| `enc` | `A256GCM` |
| `v` | `1` |
| `pair` | Pair identifier, 32 lowercase hexadecimal characters |
| `route` | Mailbox identifier, 32 lowercase hexadecimal characters |
| `mid` | HTTP message identifier, 32 lowercase hexadecimal characters |
| `direction` | `editor-to-app` or `app-to-editor` |

The plaintext is a UTF-8 JSON object containing `text` (a string) and, for a reply, `reply_to` (32 lowercase hexadecimal characters). Omit `reply_to` for messages that are not replies. Reject explicit `null`, duplicate or unknown members, invalid Unicode, trailing data, unsupported headers, and malformed compact encoding. JSON member order is not fixed.

Each limit applies: at most 65,536 envelope bytes, 1,024 decoded header bytes, 49,152 decoded plaintext JSON bytes, and 8,192 UTF-8 bytes in `text`. JSON escaping can exceed a serialization limit even when the text meets its own limit.

## Trust and key use

Supply the expected pair, direction, and route from trusted local configuration. Supply the expected message identifier from the HTTP operation. Select the receive key from local configuration. Accept plaintext only after verifying the authentication tag and comparing all four authenticated fields with the expected context. An authenticated envelope grants no permission to start or steer Straps and does not establish freshness. The relay can read all protected header fields. It cannot decrypt `text` or `reply_to` without a direction key.

Provision independent random 32-byte keys for the two directions through an authenticated, confidential channel outside the relay. The planned import confirms the relay origin and pair identity; confirmation alone cannot authenticate the pairing file. Static keys provide no forward secrecy. Before production use, the sender must persist a reservation before each encryption and stop after at most 2²⁰ reservations per direction key. Replace keys if reservation state is lost or restored. Retry a submission with the same message identifier and exact saved envelope bytes. Store duplicate detection before acknowledging a message. The reference codecs enforce none of these persistence requirements.

If a key is compromised, clients must reject envelopes under it. Provision a fresh pair, routes, and keys. Revoke the old relay credentials while retaining the old routes in the relay registry. If the 64-route registry is full, stop provisioning until an operator can migrate or retire routes. Migration and quarantine procedures remain outside this codec step.

## Run the interoperability checks

From the workspace root, build and test the Rust example with the commands in [the Rust README](rust/README.md). Build and test the JVM launcher, then run the shared checks:

```sh
ref=github:NixOS/nixpkgs/332be32d7d0c4a8958a51915e145e99171b16107
export JAVA_HOME="$(nix eval --raw "$ref#jdk17.outPath")"
(cd straps-message-protocol/jvm && nix shell "$ref#jdk17" -c ./gradlew --no-daemon clean test installDist --dependency-verification strict)
(cd straps-message-protocol && nix shell "$ref#python3" "$ref#jdk17" -c python3 fixtures/check.py)
(cd straps-message-protocol && nix shell "$ref#python3" "$ref#jdk17" -c python3 fixtures/check.py --counterfactuals)
```

The shared checks decode `fixtures/known-answer.json` in each codec and send envelopes from each encoder to the other decoder. The known-answer fixture uses a public test key and fixed initialization vector. Use these launchers with throwaway keys only. The JVM tests do not exercise Android.

From the workspace root, build the Rust helper and JVM launcher before running the disposable HTTPS exchange. Run the fixture on a trusted development host; it binds temporary loopback ports and uses throwaway credentials.

```sh
ref=github:NixOS/nixpkgs/332be32d7d0c4a8958a51915e145e99171b16107
relay=$(nix build --no-link --print-out-paths path:./straps-message-protocol/relay)
nix shell "$ref#python3" "$ref#jdk17" "$ref#openssl" "$ref#kvrocks" "$ref#neovim" \
  -c python3 straps-message-protocol/fixtures/relay_exchange.py \
  --rust straps-message-protocol/rust/target/debug/straps-message-client \
  --jvm straps-message-protocol/jvm/build/install/straps-message-jvm/bin/straps-message-endpoint \
  --relay "$relay/bin/straps-relay"
```

The exchange sends an editor message with the Rust helper and sends a reply with the Kotlin endpoint. Headless Neovim displays the reply through `:MessengerReceive`. The fixture does not start the Android app.
