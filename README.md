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

Build the Rust helper with `cargo build --locked` in `rust/`, using [the pinned build environment](rust/README.md), and put `straps-message-client` on `PATH`. Run the relay behind HTTPS with a trusted certificate. Set `state` to the Neovim plugin's state directory, `~/.local/state/nvim/straps-messenger` by default (see below); it must be new, private and outside the workspace.

### Pair with a code

**Use a code only from a machine you control. Paste the check value only right after you select Approve on relay in the Straps app; otherwise read it from the app or your own `provision` output.** This path needs a relay with [pairing and phone approval enabled](relay/README.md#approve-a-pair-from-a-phone). Before you start, install the Straps app on the phone ([Android build](https://github.com/ducharmemp/straps-messaging-android)) and enroll the phone's passkey as the relay approver ([enrollment](relay/README.md#enroll-the-approver-once) needs `sudo straps-relay start-pair` on the relay host). The relay starts only with at least one statically configured pair, so a new relay needs one pair from [manual provisioning](#provision-manually) first. Keep that pair's `editor` object out of `$state`, because `pair` refuses a state directory that already holds a pairing.

1. On the machine, run `straps-message-client --state "$state" pair https://relay.example.org "Work laptop"`. The second argument is the label the phone shows (1–64 UTF-8 bytes, without the control and format code points listed in [Pairing protocol v1](#pairing-protocol-v1), and without leading, trailing or repeated spaces). The command prints a QR code, the relay origin, and a pairing code of 26 characters in five hyphen-separated groups on stderr; the app accepts the code with or without hyphens. The code expires after 270 seconds. The machine's number prompt waits without a time limit; if you cancel on the phone, press Ctrl-C on the machine. If `pair` reports `relay returned 404 when opening the pairing session`, the relay has pairing disabled or its proxy does not forward `/v1/pairing/`.
2. In the Android app, select **Pair with machine**, then scan the QR code or type the origin and code. Check that the label and relay match the machine you started, then select **Import**. The app disables **Import** when fewer than 30 seconds of session time remain.
3. The phone shows a 6-digit number. Type it at the machine's prompt. The machine needs at least 20 seconds of session time left to save, so after selecting **Import** close to the 30-second limit you have about 10 seconds to type it. A mismatch aborts without writing state; select **Cancel pairing** on the phone and start again.
4. The machine saves its pairing, prints a second 6-digit number on stderr, and prints `{"status":"initialized","pair":…,"label":…}` on stdout. Type that number on the phone within 3 minutes. The phone marks the pair confirmed only when the number matches.
5. On the phone, select **Approve on relay**. The app copies the check value to the clipboard, and the browser opens the relay's approval page with the two routes under review. Paste the check value into the page, or type the value the app shows. Compare the pair ID with the one the machine printed in step 4, then approve with your passkey. The app also shows the check value under the pair's name.
6. Verify the pair: on the machine, run `echo '{"text":"paired"}' | straps-message-client --state "$state" send`, then select **Refresh inbox** on the phone. `send` prints `{"status":"sent","pending":0}`. Expect the message under the machine's label and no "Not approved on relay yet". If `send` fails with `relay send returned 401; saved for retry`, the relay has not approved the routes: repeat step 5, then run `straps-message-client --state "$state" retry </dev/null`.

If the phone does not show **Paired** after the machine printed its number, delete the machine's state directory and pair again; `pair` refuses to run while the directory holds a pairing. The machine deletes its new pairing and prints no number whenever it cannot confirm that the relay stored its final message. The pairing code never travels to the relay. The relay receives the slot ID, `SHA-256(W)`, `W` and the commitment `c`, which derive from the code or the machine's secret nonce, plus public keys, ciphertext and authentication tags. Each code-derived value lets the relay test guesses of the code offline; the code's 128 random bits make that search infeasible. The relay also sees both devices' IP addresses, the timing of each message, and whether the machine wrote its final message, which tells it whether a confirmation failed.

### Provision manually

Run `straps-message-client --state "$state" provision https://relay.example.org 127.0.0.1:8080` with standard output redirected into a new private file (`umask 077`). The output contains secret `editor` and `app` objects, a `relay` object containing bearer digests, and a `check` value for phone approval. Do not paste the file into a transcript. Separate the objects without printing them to a terminal.

Register the pair's two routes in one of two ways:

- **Manual configuration:** On a new relay, install only the `relay` object as the static config. On an existing relay, append the two routes to the config, keep all existing static routes, and restart the service. See [relay deployment](relay/README.md#deploy-on-nixos).
- **Phone approval:** On a running relay with [phone approval enabled](relay/README.md#approve-a-pair-from-a-phone), register an additional pair without editing the config. On the trusted provisioning machine, run `jq '.relay.routes' provision.json > routes.json`, where `provision.json` is the private provisioning output. Transfer only `routes.json` to the approval page through an authenticated channel. Type the `check` value from the trusted output when the page asks for it; the page reveals the pair ID and enables approval only when the value matches the pasted routes. Compare the full pair ID, both route IDs and directions, and all four bearer digests with the trusted output before approving. Never submit the provisioning bundle, raw bearer tokens, or private keys to the relay.

Pass the `editor` object on stdin to `straps-message-client --state "$state" init`. Transfer the `app` object through an authenticated, confidential channel. Import it on Android with the document picker and confirm the origin and pair ID. Remove the secret transfer copies after import. Never reimport an old bundle after losing or restoring state; provision a fresh pair. The clients cannot detect reuse after total local state loss.

Install this repository as a Neovim plugin and call `require('straps_messenger').setup()`. By default the plugin runs `straps-message-client` from `PATH` with the state directory `stdpath('state') .. '/straps-messenger'`, which is `~/.local/state/nvim/straps-messenger` unless `XDG_STATE_HOME` or `NVIM_APPNAME` changes it. Pass `helper` as a command name or an absolute path, and `state` as an absolute path, to override them: `setup({ helper = '/absolute/path/to/straps-message-client', state = '/absolute/path/to/state' })`. Setup creates the state directory's parent; the helper creates the state directory itself with mode 0700. Fetch the next relay envelope with `:MessengerReceive`. Reopen saved messages with `:MessengerInbox` or use `:MessengerInbox 16` for the next page. Open a composer with `:MessengerDraft` or `:MessengerReply <message-id>`. Use `:MessengerSend` to review and approve the outgoing text. See [the Android build instructions](https://github.com/ducharmemp/straps-messaging-android#toolchain).

## Contact the paired Android app from Straps

**Update the Android app first, then rebuild and install the Rust helper, then update the Lua plugin.** Older Android clients reject v3 and leave the message queued. Older helpers reject `thread_id`.

Load Straps before setup. Set `agent_messages = true` in `require('straps_messenger').setup({...})`. The option defaults to off. `ask_user` continues to ask in Neovim.

Both tools use one thread per live Straps session buffer. A title change or transcript rollover keeps the thread. Reopening a saved transcript in a new buffer starts a new thread. Each message carries the session title at submission or `Untitled task` if the title is missing or unusable. To check the upgrade, send two updates from one session and one from another session with the same title. Refresh the app and check that the first two updates share a thread and the third appears in a separate thread.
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
| `v` | `1` for ordinary messages, `2` for titled editor messages, `3` for threaded editor messages |
| `pair` | Pair identifier, 32 lowercase hexadecimal characters |
| `route` | Mailbox identifier, 32 lowercase hexadecimal characters |
| `mid` | HTTP message identifier, 32 lowercase hexadecimal characters |
| `direction` | `editor-to-app` or `app-to-editor` |

The v1 plaintext is a UTF-8 JSON object containing `text` (a string) and, for a reply, `reply_to` (32 lowercase hexadecimal characters). Omit `reply_to` for messages that are not replies. Reject explicit `null`, duplicate or unknown members, invalid Unicode, trailing data, unsupported headers, and malformed compact encoding. JSON member order is not fixed.

### Message protocol v2

Version 2 adds one required plaintext member: `from`, a display title of 1 to 8,192 UTF-8 bytes with no ASCII control characters (U+0000–001F or U+007F). Accept v2 only in the `editor-to-app` direction. Version 1 forbids `from`. Ordinary editor sends and Android replies continue to use v1. Pairing documents, relay routes and keys are unchanged.

### Message protocol v3

Version 3 requires the v2 `from` field and adds `thread_id` to the encrypted plaintext. Generate 16 random bytes per live session buffer and encode them as 32 lowercase hexadecimal characters. Accept v3 only in the `editor-to-app` direction. Reject `thread_id` in v1 and v2.

Group messages by pair and `thread_id`. Titles can change or match across threads. Android replies use v1 with `reply_to` set to the selected message’s `mid`. Each question waits for a reply to its own `mid`.

### Message limits
Each limit applies: at most 65,536 envelope bytes, 1,024 decoded header bytes, 49,152 decoded plaintext JSON bytes, and 8,192 UTF-8 bytes in `text`. JSON escaping can exceed a serialization limit even when the text meets its own limit.

## Trust and key use

Supply the expected pair, direction, and route from trusted local configuration. Supply the expected message identifier from the HTTP operation. Select the receive key from local configuration. Accept plaintext only after verifying the authentication tag and comparing all four authenticated fields with the expected context. An authenticated envelope grants no permission to start or steer Straps and does not establish freshness. The relay can read all protected header fields. It cannot decrypt `text`, `from`, `thread_id` or `reply_to` without a direction key.

Provision independent random 32-byte keys for the two directions, either with `pair` (see [Pairing protocol v1](#pairing-protocol-v1)) or through an authenticated, confidential channel outside the relay. File import confirms the relay origin and pair identity; confirmation alone cannot authenticate the pairing file. Static keys provide no forward secrecy. The sender must persist a reservation before each encryption and stop after at most 2²⁰ reservations per direction key. Replace keys if reservation state is lost or restored. Retry a submission with the same message identifier and exact saved envelope bytes. Store duplicate detection before acknowledging a message.

If a key is compromised, clients must reject envelopes under it. Provision a fresh pair, routes, and keys. For a statically configured pair, rotate the old relay credentials while retaining the old routes in the registry. Phone-approved pairs have no credential rotation or retirement command. To contain a compromised dynamic pair, deny both old mailbox paths at the proxy and restrict direct access to the listener, or stop the relay until you can migrate. Revoking the approver alone leaves mailbox access intact. If the 64-route registry is full, stop provisioning until an operator can migrate or retire routes. Migration and quarantine procedures remain outside this codec step.

## Pairing protocol v1

The editor machine starts a session and shows a one-time code; the app answers. Both sides exchange five messages through a relay slot. Hybrid key exchange (X25519 and ML-KEM-768, the Module-Lattice-Based Key-Encapsulation Mechanism of Federal Information Processing Standard (FIPS) 203) protects the transcript, and the code authenticates both sides. HKDF is the HMAC-based key derivation function of RFC 5869, HMAC is HMAC-SHA256, and AAD is the additional authenticated data of AES-256-GCM (the Advanced Encryption Standard with a 256-bit key in Galois/Counter Mode).

- **Code:** `S` is 16 random bytes, written as 26 Crockford base32 characters in groups of five with a final group of six. The first character is `0`–`7`. Decoders ignore case, hyphens and spaces, map `I` and `L` to `1` and `O` to `0`, and reject `U`. The QR payload is `STRAPS-PAIR-1 <origin> <code>`. Origins must be canonical HTTPS origins; clients reject other forms and never normalize them.
- **Derivations:** HKDF-SHA256 with `S` as input keying material and an empty salt gives `slot` (first 16 bytes, lowercase hex, info `straps-pair-v1 slot`), `K_auth` (info `straps-pair-v1 auth`) and `W` (info `straps-pair-v1 write`). `O` is the origin length as a big-endian u16 followed by the origin bytes.
- **Slot writes:** `K_auth` and `W` are 32 bytes. The m1 body is `SHA-256(W) ‖ m1`; every later body is `W ‖ message`. Each message is at most 4096 bytes. The relay stores each of the five indices once and serves them to any reader of the slot path; the HTTP interface and status codes are in [the relay README](relay/README.md#http-protocol). A well-formed write to index 1 of a live slot returns `409`, so an editor never retries m1 after a `201`; rewriting a later index with identical bytes returns `204`, so retries of m2 to m5 resend identical bytes. Clients resend a request that got `408` or `503` until the session deadline. Every `200`, `201` and `204` reply carries `Slot-Expires-In`; clients refuse a reply without it and end their session when the relay's deadline arrives.
- **Labels:** 1–64 UTF-8 bytes. Every implementation rejects these code points: U+0000–001F, U+007F–009F, U+00AD, U+0600–0605, U+061C, U+06DD, U+070F, U+0890–0891, U+08E2, U+180E, U+200B–200F, U+2028–202E, U+2060–206F, U+FEFF, U+FFF9–FFFB, U+110BD, U+110CD, U+13430–1343F, U+1BCA0–1BCA3, U+1D173–1D17A, U+E0001 and U+E0020–E007F. The list is the Unicode 16.0 control and format characters plus the line and paragraph separators and the unassigned U+2065; it is fixed and does not follow the platform's Unicode tables. Every implementation also rejects these characters that render nothing: U+034F, U+115F–1160, U+17B4–17B5, U+180B–180F, U+2800, U+3164, U+FE00–FE0F, U+FFA0, U+FFF0–FFF8 and U+E0000–E0FFF (the remaining Unicode Default_Ignorable code points, the Hangul fillers and the Braille blank). Labels with emoji variation selectors are therefore refused. A label must not start or end with a space character, and must not hold two space characters in a row. The space characters are U+0020, U+00A0, U+1680, U+2000–200A, U+202F, U+205F and U+3000, the Unicode White_Space code points that the list above does not already exclude. The app checks the space rule and the render-nothing list when it adds a pair, and does not apply them to pairs saved before those rules existed. Labels from other scripts that look alike remain distinct.
- **m1** (editor, 1280 bytes): ML-KEM-768 encapsulation key (1184 bytes) ‖ X25519 public key ‖ `c` ‖ a 32-byte tag `HMAC(K_auth, "m1" ‖ O ‖ B)`, where `B` is everything before the tag and `c = SHA-256("straps-pair-v1 commit-nonce" ‖ r_E)` commits to a secret 32-byte nonce. The app rejects an m1 whose encapsulation key fails the FIPS 203 modulus check or whose X25519 key gives an all-zero shared secret.
- **m2** (app, 1152 bytes): X25519 public key ‖ ML-KEM ciphertext (1088 bytes) ‖ a 32-byte tag `HMAC(K_auth, "m2" ‖ O ‖ SHA-256(m1) ‖ B)`, with `B` as for m1.
- **Keys:** the pseudorandom key `PRK = HKDF-Extract(salt = S, X25519 shared ‖ ML-KEM shared)`. The editor rejects an m2 whose X25519 key gives an all-zero shared secret. With `T = O ‖ SHA-256(m1 ‖ m2)`, HKDF-Expand gives the 32-byte keys `k_e`, `k_a` and `k_c` with infos `straps-pair-v1 editor ‖ T`, `straps-pair-v1 app ‖ T` and `straps-pair-v1 commit ‖ T`. The phone number is the first 8 bytes of `HKDF-Expand(PRK, "straps-pair-v1 confirm" ‖ T ‖ r_E)` as a big-endian u64 modulo 10⁶; the machine number uses `straps-pair-v1 confirm-app`.
- **Sealed messages:** m3, m4 and m5 are a random 12-byte nonce ‖ AES-256-GCM ciphertext ‖ 16-byte tag, 28 to 4096 bytes in total.
- **m3** (editor): sealed under `k_e` with AAD `"m3" ‖ SHA-256(m1 ‖ m2)`, carrying `{"v":1,"r":<r_E hex>,"label","app","routes"}`, where `app` is the app's v1 pairing document and `routes` are the two relay route records. The plaintext is that JSON followed by spaces (0x20) to exactly 4068 bytes, so every m3 is 4096 bytes and its length tells the relay nothing about the label. The app requires a 4068-byte plaintext, removes the trailing spaces and parses the rest. The app checks `r_E` against `c` before it uses any other bundle field. The editor generates the `app` document and routes for each attempt and discards them when the attempt fails: an attacker who holds `S` and wins the race to write m2 receives that m3 plaintext, so its credentials must never be reused or registered before the numbers match. `v` is the JSON integer 1 and `r` is 64 lowercase hex characters. `routes` holds exactly two records, `editor-to-app` first, with the same lowercase hex `pair`, distinct lowercase hex IDs and four distinct lowercase hex digests. The `app` document's origin equals the session origin, its `send.route` equals the `app-to-editor` ID, its `receive.route` equals the `editor-to-app` ID, its `pair` equals the routes' `pair`, SHA-256 of its `send.token` equals the `app-to-editor` record's `send_sha256`, and SHA-256 of its `receive.token` equals the `editor-to-app` record's `receive_sha256`. That `pair` is the pair ID that m4 and m5 carry.
- **m4** (app) and **m5** (editor): sealed under `k_a` with AAD `"m4" ‖ SHA-256(m1 ‖ m2 ‖ m3)` and under `k_c` with AAD `"m5" ‖ SHA-256(m1 ‖ m2 ‖ m3 ‖ m4)`. Each carries `{"v":1,"status":"imported"}` or `{"v":1,"status":"committed"}` with a `pair` member holding the pair ID; the receiver rejects any other status or pair. Receivers reject unknown and duplicate members in the m3, m4 and m5 plaintexts.
- **Timing:** the relay accepts writes for 270 seconds after m1 and serves reads for 300 seconds. The app enables **Import** only while at least 30 seconds remain, the editor saves only while at least 20 seconds remain, and the app waits 180 seconds after m5 for the machine's number.

The editor writes state only when the user types the phone's number, and the app confirms a pair only when the user types the machine's number. An attacker who holds `S` and substitutes messages succeeds with probability about 10⁻⁶ per session. The commitment to `r_E` stops that attacker from searching for a matching number. A code from an attacker's machine pairs the phone with that machine; labels are chosen by the machine.

The approval check value is the first 60 bits of `SHA-256("straps-pair-v1 routes" ‖ R)`, written as 12 Crockford base32 characters in groups of four (the approval page strips whitespace and hyphens, uppercases with Unicode case mapping, and reads `O` as `0` and `I` or `L` as `1`), where `R` is the routes JSON array ordered `editor-to-app`, `app-to-editor` with keys `pair`, `direction`, `id`, `send_sha256`, `receive_sha256` and no whitespace. The value has 60 bits, so finding substitute routes that match the value of routes the attacker did not choose (a second preimage) takes about 2⁶⁰ SHA-256 evaluations. A party that generates both route sets finds a collision in about 2³⁰ evaluations; only the user's own machine generates routes, so no party in this threat model gains from that. The app's approval link is `<origin>/admin/#routes=<R as unpadded base64url>`; the approval page accepts only the literal fragment `#routes=` followed by base64url characters, without padding, percent-encoding or other members. The page parses the JSON, shows and approves the records re-serialized in canonical form `R`, and accepts any key or record order and whitespace in the link.

## Run the component tests

Run the Rust tests using [the Rust README](rust/README.md) and the relay tests using [the relay README](relay/README.md). The plugin tests load Straps from a sibling `../straps` checkout. Set `STRAPS_ROOT` to its absolute path if it lives elsewhere. From the repository root, run:

```sh
ref=github:NixOS/nixpkgs/332be32d7d0c4a8958a51915e145e99171b16107
nix shell "$ref#python3" "$ref#neovim" -c python3 tests/plugin/run.py
```

`rust/tests/fixtures/known-answer.json`, `rust/tests/fixtures/known-answer-v2.json` and `rust/tests/fixtures/known-answer-v3.json` contain v1, v2 and v3 protocol test vectors with public test keys. `rust/tests/fixtures/pairing-known-answer.json` contains a deterministic pairing session, built on FIPS 203 ML-KEM-768 known-answer vector 0, and negative cases; `cargo run --example interop pair-vector` regenerates it. The component suites do not run a message exchange against the Android app. The `relay-pairing` NixOS check runs a full pairing between `straps-message-client pair` and the Rust app-side responder, approves the routes in a browser, and exchanges a message each way.
