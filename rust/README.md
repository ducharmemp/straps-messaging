# Rust messaging client and reference codec

The `straps-message-client` executable pairs with the Android app through a one-time code, provisions pairing documents, and exchanges encrypted messages through an HTTPS relay. The `interop` example is a test command that the `straps-message-client` package does not install; the `relay-pairing` flake check builds it separately. Its codec modes are stateless, `pair-vector` prints the deterministic pairing fixture, and `pair-respond` plays the app side of a pairing over the network.

## Messaging commands

Run `straps-message-client --state DIR COMMAND`. The state directory must have an existing parent. Commands are:

- `pair ORIGIN LABEL`: pair with the Android app through the relay's pairing slots (see [Pairing protocol v1](../README.md#pairing-protocol-v1)). Refuse to run when `DIR` already holds state. `LABEL` is the name the phone shows: 1–64 UTF-8 bytes without the excluded code points listed in [Pairing protocol v1](../README.md#pairing-protocol-v1), and without leading, trailing or repeated spaces. The command prints a QR code, the origin and the pairing code on stderr only after the relay accepts the first message, then waits up to 270 seconds for the phone's messages. It prompts on stdin for the 6-digit number the phone shows (one attempt, with no time limit; press Ctrl-C to stop `pair` after canceling on the phone, and nothing is saved) and writes the editor pairing only when the number matches and at least 20 seconds of session time remain. After the relay stores the final message, it prints the number to type on the phone on stderr and `{"status":"initialized","pair":"…","label":"…"}` on stdout. If neither the write nor a read of the slot confirms that the relay holds the final message, it deletes the state it just wrote, prints no number, tells you to select **Cancel pairing** on the phone and exits with status 1; the phone cannot confirm without that number. Slot requests time out after 5 seconds. Every request resends identical bytes after a `408` or `503` reply until the session ends; while the relay answers the first message that way, `pair` prints one line saying it is retrying. A `200`, `201` or `204` reply without `Slot-Expires-In` ends the session, because the client cannot learn the relay's deadline. Requests after the first message also retry twice after transport errors; the client never retries the first message after a transport error, because a repeated first write returns `409`. Errors before the save say that nothing was saved and to select **Cancel pairing** on the phone. If saving the pairing or removing it fails, the error says whether to delete `DIR` by hand.
- `provision ORIGIN LISTEN`: generate independent random keys, bearer credentials, route identifiers and pair identifier. Print one JSON object containing `editor`, `app`, `relay`, and `check`, the approval check value that the relay's approval page asks for. This command never opens or creates `DIR`. `ORIGIN` must be a canonical HTTPS origin without a trailing slash, credentials, path, query or fragment. `LISTEN` must be a loopback socket address.
- `init`: read the raw v1 pairing JSON object from stdin and persist it. Refuse to overwrite existing state. Print `{"status":"initialized"}`.
- `send`: read `{"text":"...","reply_to":"optional 32 lowercase hex ID"}` from stdin. Persist a reservation before encryption, then save the exact message identifier and envelope before submission. Print `{"status":"sent","pending":0}` after all pending submissions succeed.
- `send-tracked`: read the same payload as `send`. For an editor pairing, include `from` and `thread_id` to send v3. Keep the same `thread_id` across messages from one agent, even when its display title changes. Supply `from` alone for v2 or omit both fields for v1. Ordinary `send` and app-role `send-tracked` reject both fields. Save the new identifier and envelope, then submit only that envelope. On success, print `{"status":"sent","id":"<32 lowercase hex characters>"}`. Older pending submissions remain available for `retry`.
- `retry`: require empty stdin. Resubmit saved identifiers and envelope bytes without encryption or another reservation. Print the same status as `send`.
- `receive`: fetch and authenticate queued messages, save each new inbox record before acknowledging it, and print the newest 16 retained records as a JSON array. Takes no offset.
- `inbox [OFFSET]`: print up to 16 retained records without a network request, newest first by local receipt order. `OFFSET` skips that many records in this order and defaults to `0`. Use unsigned ASCII decimal digits in machine range. An offset at or beyond the record count returns `[]`.
- `reply ID`: read the saved inbox without contacting the relay. Print the earliest record in local receipt order whose `reply_to` equals `ID`, or JSON `null` if none matches. `ID` must contain 32 lowercase hexadecimal characters. A saved reply remains available if `receive` reports an acknowledgement error.

Each record contains `id`, `text` and optional `reply_to`. Titled records include `from`. Version 3 records also include `thread_id`. **Address a v1 reply to the original message's `id`.** Use offsets `16`, `32`, and so on for older records. Offsets count from the current newest record, so receiving new messages between reads shifts the pages. Output limits do not remove saved records or affect replay detection.

Errors exit with status 1 and print to stderr. A failed send retains pending submissions. An invalid queue head produces an error and remains queued. Authentication compares the protected pair, route, direction and message identifier with the pairing and relay headers. The client never follows redirects or permits plaintext HTTP. TLS uses system trust. For a private trusted certificate authority, set the standard `SSL_CERT_FILE` variable to a PEM certificate bundle. The client does not implement a certificate-verification bypass or a test-specific trust environment variable.

## Secret handling and durable state

`pair` prints the code, the QR code and the number to type on the phone on stderr and prints no secrets on stdout. The code is a one-time secret: anyone who reads it during the session can attempt to substitute messages, which the number comparison detects. Ephemeral pairing keys stay in process memory and are never written to state. `interop pair-respond` prints secret app pairing material on stdout; use it only in tests.

Provision output contains both endpoint keys and bearer credentials. Never print real pairing material in a terminal, transcript, build log or shell argument. Set `umask 077`, use a new private directory, and redirect provision stdout to a new private file with shell noclobber enabled. Extract endpoint and relay documents into separate private files without printing their contents. Transfer each endpoint document through an authenticated confidential channel. The relay document contains credential digests and no encryption keys. Keep pairing files out of version control and remove transfer copies according to your storage policy. No command needs elevated privileges.

Pairings contain `v:1`, `role` (`editor` or `app`), `origin`, `pair` (32 lowercase hex characters), and `send`/`receive` objects containing `route` (32 hex), `token` (64 hex) and `key` (64 hex). Keys and credentials for each direction must be independent. A pairing document grants no Straps execution or steering permissions.

The client creates a mode-0700 state directory with mode-0600 files. It rejects symlinks, foreign owners, group/world permissions, and multiple hard links for state files. It holds an exclusive cross-process file lock for state operations and syncs the state directory's parent on open. State replacement writes a new private file, syncs its contents, renames it, and syncs the directory. Before acknowledging a duplicate, `receive` syncs the state directory again in case the earlier command stopped between rename and sync. State contains keys and plaintext inbox messages. The filesystem and account must protect those files; encryption at rest is outside this client.

A direction key permits at most 2^20 consumed reservations, including attempts that fail after reservation. Pending and inbox records each have a 4096-record bound, and serialized state has a 128 MiB bound. Reaching a bound refuses new records; duplicate detection never expires. Replace the pair and relay credentials when a bound is reached. Never restore, roll back, duplicate or delete reservation state while retaining its keys. Lost or restored state requires fresh keys and routes. Static direction keys provide no forward secrecy. Power-loss durability relies on the filesystem honoring file and directory sync operations.

## Build and test

Run from the workspace root:

```sh
ref=github:NixOS/nixpkgs/332be32d7d0c4a8958a51915e145e99171b16107
export PKG_CONFIG_PATH="$(nix eval --raw "$ref#openssl.dev.outPath")/lib/pkgconfig"
nix shell "$ref#cargo" "$ref#rustc" "$ref#gcc" "$ref#pkg-config" "$ref#openssl.dev" -c cargo build --locked --manifest-path straps-message-protocol/rust/Cargo.toml --all-targets
nix shell "$ref#cargo" "$ref#rustc" "$ref#gcc" "$ref#pkg-config" "$ref#openssl.dev" -c cargo test --locked --manifest-path straps-message-protocol/rust/Cargo.toml
```

The test suite runs contract assertions, the pairing fixture cases, pairing sessions against an in-memory relay, and launches each assertion in a subprocess with its expected result reversed. Each reversed assertion must fail with the selected assertion name. The pairing sessions include a search attack against an 8-bit confirmation number: with the commitment the attacker matches in at most 24 of 2048 trials, and with the commitment check bypassed it matches in more than 1900.

## Test-only command

Run `straps-message-protocol/rust/target/debug/examples/interop pair-vector` to print the pairing fixture that `tests/fixtures/pairing-known-answer.json` holds, without its `kat` member. Run `interop pair-respond ORIGIN CODE` to answer a `pair` session as the app: it contacts the relay, prints the number to type on the machine on stderr, reads the machine's number from stdin, and on a match prints `{"app":<app pairing>,"routes":[…],"label":"…"}` on stdout. That output contains secret keys and bearer tokens.

Run `straps-message-protocol/rust/target/debug/examples/interop encode` or `decode`. Supply one full JSON request on standard input. Successful encoding prints one unquoted compact JWE line. Successful decoding prints one JSON payload line. Errors print to standard error and exit with status 1. Requests must fit within 1 MiB.

Encode request:

```json
{"key":"0707070707070707070707070707070707070707070707070707070707070707","context":{"pair":"11111111111111111111111111111111","route":"22222222222222222222222222222222","mid":"33333333333333333333333333333333","direction":"editor-to-app"},"payload":{"text":"hello"}}
```

Decode requests replace `payload` with `envelope`, a string containing the complete compact JWE. Keys contain 64 hexadecimal characters. Context IDs and optional payload `reply_to` contain 32 lowercase hexadecimal characters. Directions are `editor-to-app` or `app-to-editor`.

## Contract

`encode` and `decode` take a 32-byte key and caller-trusted `Context`. `decode` compares every protected context field with that trusted context. The crate uses pinned josekit 0.10.3 for `dir` and `A256GCM` compact JWE encryption and authentication, with fresh IV generation delegated to josekit.

The protected header contains exactly `alg`, `enc`, integer `v`, `pair`, `route`, `mid`, and `direction`. The v1 payload contains `text` and optional `reply_to`. Version 2 adds a required `from` string of 1–8,192 UTF-8 bytes excluding ASCII controls and DEL. Version 3 adds a required `thread_id` string of 32 lowercase hexadecimal characters to the v2 payload. The codec encrypts both fields. Versions 2 and 3 require the `editor-to-app` direction. All versions reject explicit null, duplicate and unknown fields. All five segments must use canonical unpadded base64url, with an empty encrypted-key segment, a 12-byte IV, and a 16-byte tag.

Limits apply together: 65,536 wire bytes, 1,024 decoded protected-header bytes, 49,152 decoded payload bytes, and 8,192 UTF-8 text bytes. Encoding rejects serialized payloads whose JSON escaping exceeds the payload limit even when text fits its limit. Replay prevention and key lifecycle management are outside this reference codec.
