# straps-messaging protocol

This file specifies the encrypted message format that `straps-message-client` and the [Android app](https://github.com/ducharmemp/straps-messaging-android) exchange, and the pairing protocol that gives both sides their keys. Readers: people who implement or review a client. To set up messaging, follow [Get started](README.md#get-started) instead.

## Message protocol v1

The Rust client and Android app exchange encrypted envelopes. The relay accepts the compact envelope as an opaque HTTP body.

### Envelope

Use [JWE Compact Serialization (RFC 7516)](https://www.rfc-editor.org/rfc/rfc7516), with `alg=dir` and `enc=A256GCM`. The body is ASCII and contains five dot-separated segments: protected header, encrypted key, initialization vector, ciphertext, and authentication tag. The encrypted-key segment is empty. The other segments use canonical unpadded base64url. Use a 12-byte random initialization vector and 16-byte tag. Authenticate the encoded protected header as JWE additional authenticated data.

The protected header is a UTF-8 JSON object with exactly the following members. All values are strings except `v`, which is a JSON integer.

| Member | Value |
| --- | --- |
| `alg` | `dir` |
| `enc` | `A256GCM` |
| `v` | `1` for ordinary messages, `2` for titled editor messages, `3` for threaded editor messages, `4` for phone session messages, `5` for editor session lists |
| `pair` | Pair identifier, 32 lowercase hexadecimal characters |
| `route` | Mailbox identifier, 32 lowercase hexadecimal characters |
| `mid` | HTTP message identifier, 32 lowercase hexadecimal characters |
| `direction` | `editor-to-app` or `app-to-editor` |

The v1 plaintext is a UTF-8 JSON object containing `text` (a string) and, for a reply, `reply_to` (32 lowercase hexadecimal characters). Omit `reply_to` for messages that are not replies. Reject explicit `null`, duplicate or unknown members, invalid Unicode, trailing data, unsupported headers, and malformed compact encoding. JSON member order is not fixed.

## Message protocol v2

Version 2 adds one required plaintext member: `from`, a display title of 1 to 8,192 UTF-8 bytes with no ASCII control characters (U+0000–001F or U+007F). Accept v2 only in the `editor-to-app` direction. Version 1 forbids `from`. Ordinary editor sends continue to use v1. Pairing documents, relay routes and keys are unchanged.

## Message protocol v3

Version 3 requires the v2 `from` field and adds `thread_id` to the encrypted plaintext, 32 lowercase hexadecimal characters that name one session buffer. With `session_sync` on, assign 16 random bytes to each live session buffer, including subagents. Reopening the transcript starts another thread. Without sync, the extension uses the first 32 hexadecimal characters of `SHA-256("straps-messenger thread" ‖ 0x00 ‖ realpath)` when the transcript's real path resolves and no other buffer holds that ID. Otherwise it uses 16 random bytes. The buffer keeps its ID across transcript rollover. Accept v3 only in the `editor-to-app` direction. Reject `thread_id` in v1 and v2.

Group messages by pair and `thread_id`. Titles can change or match across threads. For ordinary replies, Android sets `reply_to` to the quoted message's `mid`.

## Message protocol v4

Version 4 carries a phone message addressed to one editor session. The plaintext holds `text`, `thread_id`, `seq` and `sent_at`, and may hold `reply_to`. Only v4 carries `seq` and `sent_at`. `seq` is a JSON integer from 1 to 2²⁰: the sender's reservation count after the reservation for this message, so each `seq` the sender assigns is higher than the one before. `sent_at` is a JSON integer from 0 to 2⁵³−1, the sender's wall clock in milliseconds since the Unix epoch. The sender sets both before encryption, so a retried envelope keeps them. The sender must not encrypt a v4 while an earlier v4 is not yet accepted by the relay; otherwise the earlier one, retried later, arrives with a lower `seq` and the receiver drops it. The Android app uses v4 for request answers and chat addressed to a session on a live list (see [Message protocol v5](#message-protocol-v5)). It uses v1 for other replies. Accept v4 only in the `app-to-editor` direction. Reject `seq` and `sent_at` in v1 to v3, reject `from` in v4, and reject a non-integer or out-of-range value.

## Session sync within v3 and v4

The editor and Android app exchange JSON inside encrypted `text`. Each prefix ends with one ASCII space. Update both clients and the helper together. Earlier clients can mistake the JSON for chat.

For each editor event, serialize one JSON object with required strings `kind` and `text`. Use `user`, `agent` or `assistant` for conversation text, `permission` for a tool review, `question` for a question and `closed` when a request ends. Optional fields are `choices` (an ordered array of strings), `free` (a boolean allowing a free text answer) and `request` (32 lowercase hexadecimal characters identifying the request). Preserve the review text, including secrets, and the scope of each permission choice.

For a subagent, send a separate event on the child's thread before its first message or request. Send ancestors' events first. The event must have exactly four fields: `kind` (`subagent`), `parent` (the direct parent's thread ID, 32 lowercase hexadecimal characters distinct from the child's ID), `text` (the parent title, with the same limits as `from`) and `status` (`working`, `idle` or `unknown`, for the child). Reserve `parent` and `status` for this kind. Use the latest complete event as metadata. It grants no permission to send chat or answer a request. The v5 session list stays unchanged.

The editor reports `working` during a run, `idle` between runs and `unknown` when it lacks a run state. Repeat the event when the parent title or child status changes. Keep the last known parent ID and title after the parent closes. If the editor never observed the parent, omit the event.
Split the serialized string into fragments. Send each as a v3 `text` beginning with `STRAPS/1 ` followed by a JSON object. For example:

```text
STRAPS/1 {"id":"00112233445566778899aabbccddeeff","part":1,"total":1,"data":"{\"kind\":\"user\",\"text\":\"Hello\"}"}
```

Choose a random 32-character lowercase hexadecimal `id` per event. Each fragment has its own envelope `mid`. Number `part` from 1 through `total`, both JSON integers. Count the prefix and escaped JSON toward the `text` limit. Group fragments by pair, thread and event ID. Concatenate the `data` strings in part order and parse the event once all parts arrive. Never offer a decision on a partial review.

Send an answer as v4 on the request's thread. Set `reply_to` to `request`, even when the thread falls outside the v5 list. Begin `text` with `STRAPS-ANSWER/1 ` followed by one JSON object:

```text
STRAPS-ANSWER/1 {"index":2}
STRAPS-ANSWER/1 {"text":"Wait for the migration review."}
```

`index` selects a choice by its 1-based integer position. Accept a string `text` only when the question allows free text. Match the thread and request against a pending prompt. The first valid response in Neovim or on the phone wins. **Never treat a reserved answer as chat or a legacy reply, even if the answer is malformed or late.** Ordinary messages cannot decide permissions.

The editor queues outgoing sync events in memory until it sends them. Exiting can lose queued events. Relay retention and envelope limits still apply to each fragment.
## Message protocol v5

Version 5 carries the editor's list of sessions. The plaintext is `{"sent_at","sessions":[{"thread_id","from"}, ...]}` followed by spaces (0x20) to exactly 40,960 bytes. It starts with `{`, holds 0 to 64 sessions with distinct `thread_id`s, and each `from` holds 1 to 256 UTF-8 bytes with no ASCII control characters. `sent_at` follows the v4 rule. Receivers require the 40,960-byte length, remove the trailing spaces, require the remaining text to start with `{` and end with `}`, and parse it. The padding hides the session count and title lengths from the relay, as m3 padding does. Accept v5 only in the `editor-to-app` direction. The relay can serve an older session list in place of the newest, so a receiver must keep the highest `sent_at` it accepted per pair and reject a list with a lower or equal one. One exception applies: the receiver replaces a stored list whose `sent_at` is more than 2 hours ahead of its own clock. Without the exception, a list that an editor with a fast clock stamped would block every list the editor sends after its clock is set right. The helper rewrites the list at least every 30 minutes while a caller runs `sync` that often and the relay accepts the writes, so a receiver can treat a list older than 30 minutes as stale. The Android app treats a list as live while its age by the phone clock is from −24 hours to under 2 hours, and offers a v4 composer only for sessions on a live list. A v5 envelope never enters the message queue: the editor writes it to the route's latest slot (see [Relay latest slot](#relay-latest-slot)).

## Relay latest slot

Each route has one overwritable slot that holds the newest session list. The editor writes it with `PUT /v1/mailboxes/{route}/latest`, the route's send token and a new random `Message-Id`; the app reads it with `GET` and the receive token, and uses the returned `Message-Id` as `mid` when it decodes. A write replaces the previous envelope. The slot expires 7 days after the last write. A relay that answers `404` or `405` does not support the slot. The HTTP details are in [the relay README](relay/README.md#http-protocol).

## Message limits

Each limit applies: at most 65,536 envelope bytes, 1,024 decoded header bytes, 49,152 decoded plaintext JSON bytes, and 8,192 UTF-8 bytes in `text`. JSON escaping can exceed a serialization limit even when the text meets its own limit.

## Trust and key use

Supply the expected pair, direction, and route from trusted local configuration. Supply the expected message identifier from the HTTP operation. Select the receive key from local configuration. Accept plaintext only after verifying the authentication tag and comparing all four authenticated fields with the expected context. An authenticated envelope alone grants no permission to start or steer Straps and does not establish freshness.

With `session_sync` on, the editor trusts the existing paired phone to read full reviews and grant permissions. For v4 delivery, the helper checks that `seq` exceeds every earlier accepted sequence number, `sent_at` falls within 24 hours of its clock and a running Neovim owns the thread. The v5 list advertises at most 64 sessions. The helper can route answers to registered owners beyond that limit. Handle reserved answers as described in [Session sync](#session-sync-within-v3-and-v4). Ordinary chat can start or steer the addressed session.

The relay can withhold a v4, which is lost once a later `seq` is accepted, and can delay one by up to 24 hours by the two clocks. The relay can read all protected header fields. It cannot decrypt `text`, `from`, `thread_id`, `reply_to`, `seq`, `sent_at` or a v5 session list without a direction key. The header's `v` shows the envelope version.

Provision independent random 32-byte keys for the two directions, either with `pair` (see [Pairing protocol v1](#pairing-protocol-v1)) or through an authenticated, confidential channel outside the relay. File import confirms the relay origin and pair identity; confirmation alone cannot authenticate the pairing file. Static keys provide no forward secrecy. The sender must persist a reservation before each encryption and stop after at most 2²⁰ reservations per direction key. Replace keys if reservation state is lost or restored. Retry a submission with the same message identifier and exact saved envelope bytes. The latest slot is the exception: the editor encrypts each slot write under a new reservation and a new random identifier and never resends saved bytes. Store duplicate detection, including the highest accepted v4 `seq`, before acknowledging a message. The receiving client keeps the highest accepted v4 `seq` and drops any v4 whose `seq` is not higher, before and after it prunes old records, so the relay cannot replay a v4. The receiving helper reports a v4 whose `sent_at` differs from its clock by more than 24 hours as undeliverable, except when the helper's legacy `reply` command returns a matching reply without checking the clock. v1 to v3 duplicate detection compares message identifiers with the stored records and ends when a record is pruned.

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

### What the relay learns during pairing

The pairing code never travels to the relay. The relay receives the slot ID, `SHA-256(W)`, `W` and the commitment `c`, which derive from the code or the machine's secret nonce, plus public keys, ciphertext and authentication tags. Each code-derived value lets the relay test guesses of the code offline; the code's 128 random bits make that search infeasible. The HTTPS proxy in front of the relay receives both devices' IP addresses; the relay program discards them. The relay also sees the timing of each message and whether the machine wrote its final message, which tells it whether a confirmation failed.

### Approval check value

The approval check value is the first 60 bits of `SHA-256("straps-pair-v1 routes" ‖ R)`, written as 12 Crockford base32 characters in groups of four (the approval page strips whitespace and hyphens, uppercases with Unicode case mapping, and reads `O` as `0` and `I` or `L` as `1`), where `R` is the routes JSON array ordered `editor-to-app`, `app-to-editor` with keys `pair`, `direction`, `id`, `send_sha256`, `receive_sha256` and no whitespace. The value has 60 bits, so finding substitute routes that match the value of routes the attacker did not choose (a second preimage) takes about 2⁶⁰ SHA-256 evaluations. A party that generates both route sets finds a collision in about 2³⁰ evaluations; only the user's own machine generates routes, so no party in this threat model gains from that. The app's approval link is `<origin>/admin/#routes=<R as unpadded base64url>`; the approval page accepts only the literal fragment `#routes=` followed by base64url characters, without padding, percent-encoding or other members. The page parses the JSON, shows and approves the records re-serialized in canonical form `R`, and accepts any key or record order and whitespace in the link.
