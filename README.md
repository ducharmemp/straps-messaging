# Straps Messaging

This repository contains the Straps Neovim plugin, shared message protocol, and relay service. The Android app lives in [straps-messaging-android](https://github.com/ducharmemp/straps-messaging-android).

| Directory | Component |
| --- | --- |
| `lua/` | Neovim inbox and message composer |
| `relay/` | Opaque message queue service backed by Apache Kvrocks |
| `rust/` | Editor client helper and Rust codec |
| `rust/tests/fixtures/` | Protocol test data |

## Deploy the relay on NixOS

Import `nixosModules.default` from the repository's root flake and set `services.straps-relay.enable = true`. The module configures the relay and its own persistent Kvrocks database. See [the deployment procedure](relay/README.md#deploy-on-nixos) for the configuration file, first start, and verification.

## Set up a pair

Build the Rust helper with `cargo build --locked` in `rust/`, using [the pinned build environment](rust/README.md), and put `straps-message-client` on `PATH`. Run the relay behind HTTPS with a trusted certificate. Set `state` to the Neovim plugin's state directory, `~/.local/state/nvim/straps-messenger` by default (see below); it must be new, private and outside the workspace. Run `straps-message-client --state "$state" provision https://relay.example.org 127.0.0.1:8080` with standard output redirected into a new private file (`umask 077`). The output contains secret `editor` and `app` objects and a `relay` object containing bearer digests. Do not paste the file into a transcript. Separate the three objects without printing them to a terminal.

Register the pair's two routes in one of two ways:

- **Manual configuration:** On a new relay, install only the `relay` object as the static config. On an existing relay, append the two routes to the config, keep all existing static routes, and restart the service. See [relay deployment](relay/README.md#deploy-on-nixos).
- **Phone approval:** On a running relay with [phone approval enabled](relay/README.md#approve-a-pair-from-a-phone), register an additional pair without editing the config. On the trusted provisioning machine, run `jq '.relay.routes' provision.json > routes.json`, where `provision.json` is the private provisioning output. Transfer only `routes.json` to the approval page through an authenticated channel. Compare the full pair ID, both route IDs and directions, and all four bearer digests with the trusted output before approving. Never submit the provisioning bundle, raw bearer tokens, or private keys to the relay.

Pass the `editor` object on stdin to `straps-message-client --state "$state" init`. Transfer the `app` object through an authenticated, confidential channel. Import it on Android with the document picker and confirm the origin and pair ID. Remove the secret transfer copies after import. Never reimport an old bundle after losing or restoring state; provision a fresh pair. The clients cannot detect reuse after total local state loss.

Install this repository as a Neovim plugin and call `require('straps_messenger').setup()`. By default the plugin runs `straps-message-client` from `PATH` with the state directory `stdpath('state') .. '/straps-messenger'`, which is `~/.local/state/nvim/straps-messenger` unless `XDG_STATE_HOME` or `NVIM_APPNAME` changes it. Pass `helper` as a command name or an absolute path, and `state` as an absolute path, to override them: `setup({ helper = '/absolute/path/to/straps-message-client', state = '/absolute/path/to/state' })`. Setup creates the state directory's parent; the helper creates the state directory itself with mode 0700. Fetch the next relay envelope with `:MessengerReceive`. Reopen saved messages with `:MessengerInbox` or use `:MessengerInbox 16` for the next page. Open a composer with `:MessengerDraft` or `:MessengerReply <message-id>`. Use `:MessengerSend` to review and approve the outgoing text. See [the Android build instructions](https://github.com/ducharmemp/straps-messaging-android#toolchain).

## Contact the paired Android app from Straps

Enable `agent_messages = true` in your existing `require('straps_messenger').setup({...})` options. Load Straps before setup and rebuild `straps-message-client` for the new commands. The option defaults to off. `ask_user` continues to ask in Neovim.

**Update Android before enabling titled sends.** Older Android clients reject v2 and leave the message queued. Both app tools capture the sending session’s durable title at submission. Android shows `From: <title>` or `From: Untitled task` when no usable title exists. Renaming a session affects future messages. `Reply` targets the selected message ID even when titles match.
- Use `message_app(text)` for an occasional update that needs no answer. Success means the relay accepted the message. The app does not send push notifications; tap **Refresh** on Android to fetch it.
- Use `ask_app(question, context, choices?)` for a decision you can make from the phone. Include enough context to answer away from the editor. Reply to the question in the app; choices are suggestions and free text works. Straps waits for the first saved reply to that message ID. The reply supplies data to the tool and cannot approve a separate tool call.

Keep Neovim open while waiting. `:StrapsStop` ends the wait without recalling a submitted message. A restart does not resume the question. If the helper cannot confirm relay acceptance, avoid sending the same text as a new message: the original envelope may still be pending. Use `:MessengerRetry` only if you intend to submit **all** pending messages under their original IDs. Retry does not resume an interrupted `ask_app` wait.

## Message protocol v1

The Rust client and Android app exchange encrypted envelopes. The relay accepts the compact envelope as an opaque HTTP body.

## Envelope

Use [JWE Compact Serialization (RFC 7516)](https://www.rfc-editor.org/rfc/rfc7516), with `alg=dir` and `enc=A256GCM`. The body is ASCII and contains five dot-separated segments: protected header, encrypted key, initialization vector, ciphertext, and authentication tag. The encrypted-key segment is empty. The other segments use canonical unpadded base64url. Use a 12-byte random initialization vector and 16-byte tag. Authenticate the encoded protected header as JWE additional authenticated data.

The protected header is a UTF-8 JSON object with exactly the following members. All values are strings except `v`, which is a JSON integer.

| Member | Value |
| --- | --- |
| `alg` | `dir` |
| `enc` | `A256GCM` |
| `v` | `1`, or `2` for a titled editor-to-app message |
| `pair` | Pair identifier, 32 lowercase hexadecimal characters |
| `route` | Mailbox identifier, 32 lowercase hexadecimal characters |
| `mid` | HTTP message identifier, 32 lowercase hexadecimal characters |
| `direction` | `editor-to-app` or `app-to-editor` |

The v1 plaintext is a UTF-8 JSON object containing `text` (a string) and, for a reply, `reply_to` (32 lowercase hexadecimal characters). Omit `reply_to` for messages that are not replies. Reject explicit `null`, duplicate or unknown members, invalid Unicode, trailing data, unsupported headers, and malformed compact encoding. JSON member order is not fixed.

### Message protocol v2

Version 2 adds one required plaintext member: `from`, a display title of 1 to 8,192 UTF-8 bytes with no ASCII control characters (U+0000–001F or U+007F). Accept v2 only in the `editor-to-app` direction. Version 1 forbids `from`. Ordinary editor sends and Android replies continue to use v1. Pairing documents, relay routes and keys are unchanged.

Each limit applies: at most 65,536 envelope bytes, 1,024 decoded header bytes, 49,152 decoded plaintext JSON bytes, and 8,192 UTF-8 bytes in `text`. JSON escaping can exceed a serialization limit even when the text meets its own limit.

## Trust and key use

Supply the expected pair, direction, and route from trusted local configuration. Supply the expected message identifier from the HTTP operation. Select the receive key from local configuration. Accept plaintext only after verifying the authentication tag and comparing all four authenticated fields with the expected context. An authenticated envelope grants no permission to start or steer Straps and does not establish freshness. The relay can read all protected header fields. It cannot decrypt `text`, `from` or `reply_to` without a direction key.

Provision independent random 32-byte keys for the two directions through an authenticated, confidential channel outside the relay. Pairing import confirms the relay origin and pair identity; confirmation alone cannot authenticate the pairing file. Static keys provide no forward secrecy. The sender must persist a reservation before each encryption and stop after at most 2²⁰ reservations per direction key. Replace keys if reservation state is lost or restored. Retry a submission with the same message identifier and exact saved envelope bytes. Store duplicate detection before acknowledging a message.

If a key is compromised, clients must reject envelopes under it. Provision a fresh pair, routes, and keys. For a statically configured pair, rotate the old relay credentials while retaining the old routes in the registry. Phone-approved pairs have no credential rotation or retirement command. To contain a compromised dynamic pair, deny both old mailbox paths at the proxy and restrict direct access to the listener, or stop the relay until you can migrate. Revoking the approver alone leaves mailbox access intact. If the 64-route registry is full, stop provisioning until an operator can migrate or retire routes. Migration and quarantine procedures remain outside this codec step.

## Run the component tests

Run the Rust tests using [the Rust README](rust/README.md) and the relay tests using [the relay README](relay/README.md). The plugin tests load Straps from a sibling `../straps` checkout. Set `STRAPS_ROOT` to its absolute path if it lives elsewhere. From the repository root, run:

```sh
ref=github:NixOS/nixpkgs/332be32d7d0c4a8958a51915e145e99171b16107
nix shell "$ref#python3" "$ref#neovim" -c python3 tests/plugin/run.py
```

`rust/tests/fixtures/known-answer.json` and `rust/tests/fixtures/known-answer-v2.json` contain v1 and v2 protocol test vectors with public test keys. The component suites do not run a message exchange against the Android app.
