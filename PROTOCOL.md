# straps-messaging protocol

This file specifies the encrypted message format that `straps-message-client`, the [Android app](https://github.com/ducharmemp/straps-messaging-android) and the iOS app exchange, and the pairing protocol that gives both sides their keys. Readers: people who implement or review a client. To set up messaging, follow [Get started](README.md#get-started) instead.

## Message protocol v6

The Rust client and the apps exchange encrypted envelopes. The relay accepts the compact envelope as an opaque HTTP body. Version 6 replaces versions 1 to 5; no client decodes the earlier versions. Update the relay, the helper, the Neovim extension and the apps together (see [Upgrading](README.md#upgrading)).

### Envelope

Use [JWE Compact Serialization (RFC 7516)](https://www.rfc-editor.org/rfc/rfc7516), with `alg=dir` and `enc=A256GCM`. The body is ASCII and contains five dot-separated segments: protected header, encrypted key, initialization vector, ciphertext, and authentication tag. The encrypted-key segment is empty. The other segments use canonical unpadded base64url. Use a 12-byte random initialization vector and 16-byte tag. Authenticate the encoded protected header as JWE additional authenticated data.

The protected header is a UTF-8 JSON object with exactly the following members. All values are strings except `v`, which is a JSON integer.

| Member | Value |
| --- | --- |
| `alg` | `dir` |
| `enc` | `A256GCM` |
| `v` | `6` |
| `pair` | Pair identifier, 32 lowercase hexadecimal characters |
| `route` | Mailbox identifier, 32 lowercase hexadecimal characters |
| `mid` | HTTP message identifier, 32 lowercase hexadecimal characters |
| `direction` | `editor-to-app` or `app-to-editor` |

`v` changes only when the encryption or the plaintext framing below changes. New content is a new record type, record member, section or section member, and needs no new version.

The plaintext is a UTF-8 JSON object whose `k` member is `chunk` or `section`. A chunk travels through the message queue and a section through a relay slot. Reject a chunk read from a slot and a section read from the queue. For both objects, reject explicit `null`, duplicate or unknown top-level members, invalid Unicode, trailing data other than JSON whitespace, unsupported headers, and malformed compact encoding. JSON member order is not fixed. Inside a record or a section `body`, the last of several members with one name applies.

### Chunk

```json
{"k":"chunk","seq":17,"sent_at":1767139200000,"stream":"00112233445566778899aabbccddeeff","part":1,"total":1,"data":"[{\"type\":\"note\",\"id\":\"…\",\"at\":1767139200000,\"body\":{\"text\":\"Hello\"}}]"}
```

A chunk has exactly these seven members, in both directions.

- `seq` is a JSON integer from 1 to 2²⁰: the sender's reservation count after the reservation for this chunk, so each `seq` a sender assigns is higher than the one before.
- `sent_at` is a JSON integer from 0 to 2⁵³−1, the sender's wall clock in milliseconds since the Unix epoch. The sender sets `seq` and `sent_at` before encryption, so a retried envelope keeps them.
- `stream` is 32 lowercase hexadecimal characters chosen at random per stream. `part` and `total` are JSON integers with 1 ≤ `part` ≤ `total` ≤ 16.
- `data` is a string. The `data` strings of a stream's parts, concatenated in part order, are one JSON array of [records](#record). The concatenation holds at most 524,288 bytes.

A sender packs whole records into one chunk with `total` 1, up to the plaintext limit. It splits only a record that does not fit one chunk, into a stream that holds that record alone. The apps send only streams with `total` 1.

A sender keeps one ordered list of envelopes that the relay has not yet accepted, and submits them strictly in `seq` order. It must not submit a chunk while an earlier one is not yet accepted; otherwise the earlier one, retried later, arrives with a lower `seq` and the receiver drops it. One exception applies: an app sends a chunk that holds only a `machine.watch` record once, while its list is empty, and never lists or retries it. A later chunk can therefore arrive first.

A receiver stores the highest `seq` it accepted per pair and drops a chunk whose `seq` is not higher. The editor does not count a dropped chunk with `total` 1 that holds only `machine.watch` records as a replay. A receiver stores a partial stream before it acknowledges the chunk, and discards a partial stream when a chunk of another stream arrives or a part arrives out of order. It parses the records only when every part has arrived. Never offer a decision on a partial record.

A receiver that reads an envelope that it cannot authenticate or parse acknowledges it, drops it and counts it, so one bad envelope cannot block the queue. The same rule removes a version 1 to 5 envelope that was queued before the upgrade.

The relay can serve a batch again when an acknowledgment was lost. A receiver stores the message identifiers of the last batch it saved, and acknowledges a chunk with one of those identifiers without counting it as a replay.

### Record

```json
{"type":"session.message","id":"00112233445566778899aabbccddeeff","thread":"0123456789abcdef0123456789abcdef","at":1767139200000,"body":{"role":"assistant","text":"Done."}}
```

| Member | Value |
| --- | --- |
| `type` | 1 to 64 characters from `a`–`z`, `0`–`9`, `.`, `_` and `-` |
| `id` | 32 lowercase hexadecimal characters, random per record |
| `thread` | 32 lowercase hexadecimal characters that name one session buffer. Required when `type` begins with `session.`; optional otherwise |
| `at` | JSON integer from 0 to 2⁵³−1, the sender's wall clock in milliseconds when it created the record |
| `body` | A JSON object |

A record is well formed when it is a JSON object that holds `type`, `id`, `at` and `body` with the value forms above, and a `thread` of the form above when one is required or present. A receiver drops a record that is not well formed, and drops a record whose `id` it already stores.

**A receiver stores every well-formed record except `machine.watch` as it arrived, including a record whose type it does not know and members it does not know, and acts only on the types and members it knows.** It does not show an unknown record, count it as unread or raise an alert for it. A later client version can read the stored records.

Three types are strict, because they carry decisions. For `session.prompt`, `session.closed` and `session.answer`, the record and its `body` must hold exactly the members listed here. A receiver drops a strict record that breaks its rules. **Never treat a `session.answer` as chat, even if it is malformed or late.**

Types from the editor to the app:

| Type | Body |
| --- | --- |
| `session.info` | `title` (1 to 256 UTF-8 bytes, no ASCII control characters) and, for a subagent, `parent` (the direct parent's thread ID, distinct from `thread`). Send it before the thread's first other record and when either value changes. Send ancestors first. |
| `session.message` | `role` (`user`, `assistant` or `agent`) and `text` |
| `session.prompt` | `request` (32 lowercase hexadecimal characters), `kind` (`permission` or `question`), `text` (holding at least one character other than U+0020, U+0009, U+000A and U+000D), `choices` (an ordered array of strings) and `free` (a boolean that allows a free text answer). Either `choices` is non-empty or `free` is `true`. Preserve the review text, including secrets, and the scope of each permission choice. |
| `session.closed` | `request` and `text` |
| `note` | `text`, and optionally `title` (the `session.info` title rule) and `reply` (the `id` of a `note.reply`). A message outside a session: a sender sets no `thread`, and a receiver ignores one. |

Types from the app to the editor. Each `text` holds at most 8,192 UTF-8 bytes.

| Type | Body |
| --- | --- |
| `session.send` | `text`, and optionally `reply` (the `id` of a record in the thread). Chat for the session; it can start or steer the session. |
| `session.answer` | `request`, and exactly one of `index` (a JSON integer from 1 to 2⁵³−1, the 1-based position of a choice) and `text` (accepted only when the prompt allows free text). Match `thread` and `request` against a pending prompt. The first valid response in Neovim or on the phone wins. |
| `note.reply` | `text` and `reply` (the `id` of a `note`) |
| `machine.watch` | An empty object, without `thread`. It asks the editor to publish the `stats` section for 60 seconds from receipt. The editor acts on it, does not store it, and ignores it when the chunk's `sent_at` is more than 5 minutes from its own clock. |

An app sends `machine.watch` only while the user views the machine, the `machine` section holds `live`, the `machine` slot's age is under 180 seconds and no send is pending for the pair. It sends one again every 45 seconds while the view stays open, and every 5 minutes when 20 seconds pass after an accepted watch without a new sample and without a failed slot read. After a request that failed, it sends a new `machine.watch` 5 seconds later, with a new `seq` and a new reservation.

A `session.info` grants no permission to send chat or answer a request. The app keeps the last `title` and `parent` it received for a thread after the session closes.

The editor queues outgoing records in memory until the helper accepts them. Exiting can lose queued records. Relay retention and envelope limits apply to each chunk.

### Section

```json
{"k":"section","name":"sessions","sent_at":1767139200000,"body":{"items":[],"cut":0}}
```

A section holds state that the editor overwrites, where a chunk holds events that it appends. A section has exactly these four members: `k`, `name` (the record `type` character rule), `sent_at` (the chunk rule) and `body` (a JSON object). The sender follows the JSON with spaces (0x20) to exactly 1,024, 4,096, 16,384 or 40,960 bytes, the smallest of the four that fits. Receivers require one of the four lengths, remove the trailing spaces, require the remaining text to start with `{` and end with `}`, and parse it. The padding hides most of the content length from the relay. Accept a section only in the `editor-to-app` direction.

A receiver stores a section it does not know by `name`, and ignores and keeps `body` members it does not know.

The relay can serve an older section in place of the newest, so a receiver keeps the highest `sent_at` it accepted per pair and `name`, and rejects a section with a lower or equal one. One exception applies: the receiver replaces a stored section whose `sent_at` is more than 2 hours ahead of its own clock. Without the exception, a section that an editor with a fast clock stamped would block every section the editor sends after its clock is set right. The receiver keeps the highest `sent_at` for a name after the section itself is gone. A sender gives each new envelope of a section a `sent_at` higher than the one before it for that name, also after its clock steps back or after it stopped publishing the name for a time.

Sections that this specification defines:

- `sessions`: `{"items":[…],"cut":n}`. `items` holds 0 to 64 objects with distinct `thread` values. Each holds `thread`, `title` (the `session.info` rule), `status` (`working`, `blocked`, `idle` or `unknown`; a receiver reads any other string as `unknown`), `as_of` (a JSON integer, the editor's wall clock in milliseconds when the item's other members last changed), and optionally `parent` (a thread ID) and `open` (an array of at most 16 request IDs, the session's open prompts; absent when the editor does not send session records or the session has more than 16 open prompts). `cut` is the count of sessions that the 64-item limit left out. The editor reports `working` during a run, `blocked` while a run waits for the user, `idle` between runs and `unknown` when it lacks a run state.
- `machine`: `{"host","instances":[{"id","cwd","sessions"}]}`, and optionally `system` and `live`. `host` is the machine's host name, at most 255 UTF-8 bytes. `instances` holds at most 16 running Neovim instances: `id` (32 lowercase hexadecimal characters), `cwd` (the working directory, cut to 256 UTF-8 bytes) and `sessions` (the count of that instance's sessions). `system` is `{"os","kernel","arch","cpu","cores","memory","boot"}`: four strings of at most 128 UTF-8 bytes, the count of logical cores, the total memory that the operating system reports, in bytes, and the boot time in milliseconds since the Unix epoch. `live` is `true` when the helper acts on `machine.watch`. A receiver shows the machine without a `system` that is absent or malformed. It replaces control and format characters in the host name, the `system` strings and the process names with U+FFFD before it shows them.
- `stats`: one sample of the machine, written about every 2 seconds while a `machine.watch` is active: `{"at","cpu","cores","load","memory","swap","network","sessions","cut"}`. `at` is the sample's time by the editor's clock in milliseconds. `cpu` is an integer from 0 to 100, and `cores` holds one such integer for each of the first 256 logical cores. `load` holds the 1, 5 and 15 minute load averages. `memory` and `swap` are `{"used","total"}` in bytes. `network` is `{"rx","tx"}` in bytes per second, summed over the physical interfaces, or over every interface except loopback when the machine has no physical one. `sessions` is `[{"thread","processes":[{"pid","name","cpu","memory"}]}]` with the processes that the session's commands started: `name` without arguments, at most 64 UTF-8 bytes, `cpu` as an integer percentage of one core, which can exceed 100, and `memory` in bytes. A sample holds the 20 busiest processes at most, grouped by session, with the sessions and the processes of each in order of `cpu`, and `cut` counts the others. Every count, size and time is an integer from 0 to 2⁵³−1, and the three `load` values are numbers of 0 or more. A receiver does not check the order. It drops a sample that breaks another of these rules, or whose `at` is more than 6 minutes from its own clock, and keeps the one before it. The time limit stops a relay from showing old samples to an app that kept no `sent_at`. The body is for display only, so a receiver can keep this section and its highest `sent_at` in memory. `sent_at` orders the samples and can differ from `at`. The slot keeps the last sample after the watch ends, so a receiver treats a sample as current only when its `Message-Id` changed while the user was viewing the machine, and it does not count the first one it reads after a failed read.
- Any other name belongs to an extension. The helper publishes it as `{"instances":[{"id","body"}]}`, one entry per Neovim instance that supplied a body.

A receiver uses a `sessions` section as follows.

- A thread that is absent from the section has ended when `cut` is 0 and the section's `sent_at` is later than the `at` of the newest record the receiver received from the editor for the thread (its own `session.send` and `session.answer` records carry the phone's clock and do not count); both times come from the editor machine's clock. Otherwise the receiver cannot tell, and treats the status as `unknown`: records can arrive before the section that lists their session.
- A prompt is open until its `session.closed` arrives, until the receiver stores its own `session.answer` for it, or until an item for its thread has an `as_of` later than the prompt's `at` and an `open` list without its `request`. The two times come from the same editor clock.
- A session with a non-empty `open` list waits for the user, whatever its `status` says.

## Relay slots

Each route has 16 overwritable slots, numbered 0 to 15. The editor writes a section with `PUT /v1/mailboxes/{route}/slots/{n}`, the route's send token and a `Message-Id`; the app reads it with `GET` and the receive token, and uses the returned `Message-Id` as `mid` when it decodes. A write replaces the previous envelope. A slot expires 7 days after its last write. The helper assigns slot numbers; a receiver identifies a section by its `name` and ignores the number. A relay that answers `404` or `405` does not support slots.

`GET /v1/mailboxes/{route}/slots` with the receive token lists the live slots: `{"slots":[{"n":0,"id":"<Message-Id>","age":12}]}`, where `age` is the whole seconds since the slot's last write by the relay's clock. A receiver reads a slot only when its `id` differs from the one it stored, and deletes a stored section when its slot number leaves the listing, except the `sessions` section: a relay slot expires 7 days after its last write, and the receiver keeps the last session list, also when a section of another name takes its slot number, so that ended sessions and closed prompts stay ended and closed. When a receiver rejects a slot's new envelope, it keeps the section it stored from that slot and does not read that `id` again. A `stats` envelope that authenticates shows that the slot no longer holds the earlier section, so the receiver deletes that section by the rule above, also when it drops the sample. One exception applies: while the user views the machine, an app lists the slots until it finds the `stats` section and then reads that slot every 2 seconds without a listing. It lists the slots again when the slot is empty or holds another section.

A `PUT` with the `Message-Id` and body of the stored envelope is a touch: it resets the slot's age and expiry and changes nothing else. The helper touches the `machine` slot every 60 seconds while a Neovim instance runs `sync`, and every other slot that an instance still supplies every 30 minutes. A receiver reads the editor's liveness from the `age` of the `machine` slot, so neither device's clock affects it. The relay can misreport `age`; the value affects only the display and the decision to send `machine.watch`. A section name that no instance supplies is no longer touched, and the helper reuses its slot number 7 days after the last write.

The HTTP details are in [the relay README](relay/README.md#http-protocol).

## Message limits

Each limit applies: at most 65,536 envelope bytes, 1,024 decoded header bytes and 40,960 decoded plaintext bytes. The relay returns at most 32 envelopes and 1,048,576 body bytes per batch read. JSON escaping counts toward each limit.

## Trust and key use

Supply the expected pair, direction, and route from trusted local configuration. Supply the expected message identifier from the HTTP operation. Select the receive key from local configuration. Accept plaintext only after verifying the authentication tag and comparing all four authenticated fields with the expected context. An authenticated envelope alone grants no permission to start or steer Straps and does not establish freshness.

With `session_sync` on, the editor trusts the existing paired phone to read full reviews and grant permissions. Before the helper delivers a `session.send` or `session.answer`, it checks that the chunk's `seq` exceeds every earlier accepted sequence number, that the chunk's `sent_at` falls within 24 hours of its clock and that a running Neovim owns the thread. The `sessions` section advertises at most 64 sessions. The helper can route answers to registered owners beyond that limit.

The relay can withhold a chunk, which is lost once a later `seq` is accepted, and can delay one by up to 24 hours by the two clocks. The relay can read all protected header fields, the size of each envelope, which of the four section sizes a slot holds, the slot number and the time of each write and touch. It cannot decrypt a chunk or a section without a direction key.

Provision independent random 32-byte keys for the two directions, either with `pair` (see [Pairing protocol v1](#pairing-protocol-v1)) or through an authenticated, confidential channel outside the relay. File import confirms the relay origin and pair identity; confirmation alone cannot authenticate the pairing file. Static keys provide no forward secrecy. The sender must persist a reservation before each encryption and stop after at most 2²⁰ reservations per direction key. Replace keys if reservation state is lost or restored. Retry a queue submission with the same message identifier and exact saved envelope bytes. A slot write differs: the editor encrypts each changed section under a new reservation and a new random identifier, and a touch resends the saved identifier and bytes without a reservation. The helper encrypts a section when its content changed, at most once per 5 seconds per section except when a Neovim leaves and except for `stats`, and encrypts an unchanged section again when its last slot write is 6 days old, because each encryption uses a reservation. During a watch it reserves up to 30 `stats` encryptions at once, and it publishes no `stats` once 10 percent of the reservations or fewer remain. Store duplicate detection, including the highest accepted `seq` and the last batch's message identifiers, before acknowledging a message. The receiver keeps the highest accepted `seq` before and after it prunes old records, so the relay cannot replay a chunk. Record `id` duplicate detection compares with the stored records and ends when a record is pruned.

If anyone other than the pair's two devices may hold a key, clients must reject envelopes under it. Provision a fresh pair, routes, and keys. [Compromised pairs](relay/README.md#compromised-pairs) in the relay README gives the relay operator's steps.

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
