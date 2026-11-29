# Kotlin messaging endpoint

The separate `straps-messaging-android` repository keeps copies of `src/main/kotlin/straps/message/Codec.kt` and `Endpoint.kt`. The core uses Kotlin, Java HTTPS connections, Jackson, and Nimbus JOSE. Android provides persistent storage. Calls block and must run outside the Android main thread.

## Source API

`Pairing.parse(bytes: ByteArray): Pairing` validates the pairing without importing it. Show its `origin` and `pair` to the user before calling `EndpointClient.importPair`. Pairing fields are `role`, `origin`, `pair`, `send: Credentials`, and `receive: Credentials`. Credentials fields are `route`, `token`, and `key`. All fields are immutable strings. Import requires a confidential, authenticated source. Display confirmation alone does not authenticate a pairing.

Implement `EndpointStore.load(): ByteArray?` and `EndpointStore.save(state: ByteArray)`. Return null only for a state that has never been initialized. Save must atomically replace the complete opaque state, persist before returning, and throw on failure. Protect state confidentiality and integrity. Reject concurrent access to the same persistent state. The endpoint also excludes concurrent clients using the same store object, but cannot identify two different store objects pointing to one file. Never restore old state or backups. If state is lost or restored, provision fresh keys and relay routes.

Construct `EndpointClient(store: EndpointStore)`. Its synchronized methods are:

- `pairing(): Pairing?` returns the imported pairing, or null before import.
- `importPair(bytes: ByteArray): Pairing` imports into fresh state only. Replacement is forbidden.
- `send(message: Message): String` reserves an encryption attempt durably, saves a pending envelope, submits it, clears pending state after success, and returns the message identifier. The direction key stops after 2²⁰ reservations, including failed encryption attempts.
- `retry(): String?` submits pending exact envelope bytes with the same identifier. It returns null when no send is pending. A pending send prevents a new send.
- `receive(): InboxEntry?` fetches one queue head. Null means empty. It validates identifiers and the envelope, persists inbox and duplicate detection, then acknowledges. Invalid heads throw `InvalidHeadException` and remain queued for manual operator action. A repeated identifier with conflicting plaintext remains queued. An acknowledgement failure preserves the saved inbox; call receive again to retry the acknowledgement.
- `inbox(): List<InboxEntry>` returns saved messages. Entries expose `mid: String` and `message: Message`; `Message` exposes `text` and `replyTo`.
- `close()` releases the in-process store ownership. Use one active client per persistent state and close it before opening another.

A save failure stops further operations on that client. Close it and recover through the store's durability contract. Exceptions during a network operation can leave a pending send or saved inbox. `RelayException.status` contains an unexpected HTTP status. Redirects fail without following them. HTTPS connections use platform certificate and hostname validation. There is no production certificate bypass. Test source can inject an HTTPS connection factory through an internal constructor.

State is a strict version-1 JSON object with `v`, `pairing`, `reserved`, `inbox`, and optional `pending`. Treat the serialized bytes as opaque in platform storage. Inbox entries retain plaintext and message identifiers for duplicate detection. State grows with the retained inbox; no deletion or automatic retention policy exists.

## JVM integration launcher

Build and run with the pinned JDK 17:

```sh
ref=github:NixOS/nixpkgs/332be32d7d0c4a8958a51915e145e99171b16107
export JAVA_HOME="$(nix eval --raw "$ref#jdk17.outPath")"
nix shell "$ref#jdk17" -c ./gradlew --no-daemon test installDist --dependency-verification strict
build/install/straps-message-jvm/bin/straps-message-endpoint --state DIR init < pairing.json
printf '%s' '{"text":"hello"}' | build/install/straps-message-jvm/bin/straps-message-endpoint --state DIR send
build/install/straps-message-jvm/bin/straps-message-endpoint --state DIR retry
build/install/straps-message-jvm/bin/straps-message-endpoint --state DIR receive
build/install/straps-message-jvm/bin/straps-message-endpoint --state DIR inbox
```

`init` prints JSON null. `send` prints the submitted identifier as a JSON string. `retry` prints that identifier or null. `receive` and `inbox` print the complete saved inbox as an array of objects containing `mid`, `text`, and optional `reply_to`. Failures exit nonzero and print an error to standard error. `MainKt` and the `straps-message-jvm` launcher retain the codec-only encode/decode interface.

The JVM state implementation uses a process file lock, POSIX directory/file permissions, an atomic file rename, and file/directory synchronization. Use it on a local POSIX filesystem supporting those operations. State contains credentials and plaintext; this launcher does not encrypt its files. Android must use its encrypted store instead.

Use the JVM standard trust store for test certificate authorities, for example `JAVA_OPTS='-Djavax.net.ssl.trustStore=/absolute/test-ca.p12 -Djavax.net.ssl.trustStorePassword=changeit'`. HTTPS remains mandatory. The Gradle test task exercises fake HTTPS connections, persistence failures, exact retries, and invalid heads. `EndpointTest.counterfactualAssertions` inverts each new assertion and checks that the assertion fails. The parent integration runner exercises actual relay HTTPS exchange.
