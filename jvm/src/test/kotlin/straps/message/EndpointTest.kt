package straps.message

import org.junit.Assert.assertTrue
import org.junit.Test
import java.io.ByteArrayInputStream
import java.io.ByteArrayOutputStream
import java.net.URL
import java.security.Principal
import java.security.cert.Certificate
import javax.net.ssl.HttpsURLConnection

class EndpointTest {
    private val checked = mutableSetOf<String>()
    private var inverted: String? = null
    private fun check(label: String, result: Boolean) { checked.add(label); assertTrue(label, if (inverted == label) !result else result) }
    private fun rejects(label: String, action: () -> Unit) { check(label, try { action(); false } catch (_: Exception) { true }) }
    private val editor = Pairing("editor", "https://relay.example", "a".repeat(32), Credentials("b".repeat(32), "c".repeat(64), "d".repeat(64)), Credentials("e".repeat(32), "f".repeat(64), "1".repeat(64)))
    private val app get() = editor.copy(role = "app", send = editor.receive, receive = editor.send)
    private class Store : EndpointStore {
        var bytes: ByteArray? = null
        var fail = false
        val saved = mutableListOf<ByteArray>()
        override fun load() = bytes?.clone()
        override fun save(state: ByteArray) { if (fail) error("disk"); bytes = state.clone(); saved.add(state.clone()) }
    }
    private open class Connection(url: URL, private val code: Int, private val bytes: ByteArray, private val headers: Map<String?, List<String>>) : HttpsURLConnection(url) {
        val posted = ByteArrayOutputStream()
        override fun connect() {}
        override fun disconnect() {}
        override fun usingProxy() = false
        override fun getCipherSuite() = "test"
        override fun getLocalCertificates(): Array<Certificate>? = null
        override fun getServerCertificates(): Array<Certificate> = emptyArray()
        override fun getPeerPrincipal(): Principal? = null
        override fun getLocalPrincipal(): Principal? = null
        override fun getResponseCode() = code
        override fun getInputStream() = ByteArrayInputStream(bytes)
        override fun getOutputStream() = posted
        override fun getHeaderFields() = headers
    }
    @Test fun pairingValidation() {
        check("pair-roundtrip", Pairing.parse(StrictJson.bytes(editor.json())) == editor)
        for ((index, origin) in listOf("http://relay.example", "https://relay.example/", "https://relay.example?q=x", "https://relay.example#x", "https://u@relay.example", "https://RELAY.example", "https://relay.example:443", "https://relay.example:0").withIndex()) {
            rejects("origin-$index") { editor.copy(origin = origin) }
        }
        rejects("role") { editor.copy(role = "other") }
        rejects("pair-id") { editor.copy(pair = "A".repeat(32)) }
        rejects("same-key") { editor.copy(receive = editor.receive.copy(key = editor.send.key)) }
        rejects("pair-version") { Pairing.parse(StrictJson.bytes(editor.json().put("v", 2))) }
        rejects("pair-unknown") { Pairing.parse(StrictJson.bytes(editor.json().put("extra", 1))) }
    }
    @Test fun durableSendRetry() {
        val store = Store(); val calls = mutableListOf<Connection>(); var status = 503
        var observedReservation = false; var observedPending = false
        val client = EndpointClient(store) { url ->
            observedReservation = store.saved.any { StrictJson.parse(it).get("reserved").intValue() == 1 && !StrictJson.parse(it).has("pending") }
            observedPending = StrictJson.parse(store.bytes!!).has("pending")
            Connection(url, status, ByteArray(0), emptyMap()).also { calls.add(it) }
        }
        client.importPair(StrictJson.bytes(editor.json()))
        rejects("active-store") { EndpointClient(store) }
        rejects("replacement") { client.importPair(StrictJson.bytes(app.json())) }
        rejects("post-failure") { client.send(Message("héllo\n", "2".repeat(32))) }
        check("reservation-before-post", observedReservation)
        check("pending-before-post", observedPending)
        val saved = StrictJson.parse(store.bytes!!); val mid = StrictJson.string(saved.get("pending") as com.fasterxml.jackson.databind.node.ObjectNode, "mid")
        check("wire-pending", calls.single().posted.toByteArray().contentEquals(StrictJson.utf8(StrictJson.string(saved.get("pending") as com.fasterxml.jackson.databind.node.ObjectNode, "envelope"))))
        rejects("no-new-send-pending") { client.send(Message("other")) }
        status = 204
        check("retry-mid", client.retry() == mid)
        check("retry-exact", calls[0].posted.toByteArray().contentEquals(calls[1].posted.toByteArray()))
        check("no-redirect", !calls[0].instanceFollowRedirects)
        check("auth", calls[0].getRequestProperty("Authorization") == "Bearer ${editor.send.token}")
        check("pending-cleared", !StrictJson.parse(store.bytes!!).has("pending"))
        check("retry-empty", client.retry() == null)
        client.close()
        val node = StrictJson.parse(store.bytes!!).put("reserved", 1048576); store.bytes = StrictJson.bytes(node)
        val beforeCap = store.bytes!!.clone(); val savesBeforeCap = store.saved.size; var capRequests = 0
        EndpointClient(store) { url -> capRequests++; Connection(url, 201, ByteArray(0), emptyMap()) }.use { capped ->
            val failure = try { capped.send(Message("no")); null } catch (error: Exception) { error }
            check("reservation-cap", failure is IllegalArgumentException && failure.message == "direction key reservation limit reached")
            check("reservation-cap-no-save", store.saved.size == savesBeforeCap && store.bytes!!.contentEquals(beforeCap))
            check("reservation-cap-no-request", capRequests == 0)
        }
        store.bytes = StrictJson.bytes(node.put("reserved", 1048577))
        rejects("bad-state-count") { EndpointClient(store) }
    }
    @Test fun receiveDurabilityAndInvalidHeads() {
        val store = Store(); val mid = "2".repeat(32); val token = "3".repeat(32)
        var payload = StrictJson.utf8(Codec.encode(Codec.key(editor.send.key), Context(editor.pair, editor.send.route, mid, "editor-to-app"), Message("雪\n", "4".repeat(32))))
        var ackStatus = 503; var getStatus = 200; var headers = mapOf<String?, List<String>>("message-id" to listOf(mid), "ack-token" to listOf(token), "content-type" to listOf("application/octet-stream"))
        var acked = 0; var durable = false; var ackHeader = ""
        val client = EndpointClient(store) { url -> object : HttpsURLConnection(url) {
            override fun connect() {}; override fun disconnect() {}; override fun usingProxy() = false
            override fun getCipherSuite() = "test"
            override fun getLocalCertificates(): Array<Certificate>? = null
            override fun getServerCertificates(): Array<Certificate> = emptyArray()
            override fun getResponseCode(): Int {
                if (requestMethod == "DELETE") { acked++; durable = StrictJson.parse(store.bytes!!).get("inbox").size() == 1; ackHeader = getRequestProperty("Ack-Token"); return ackStatus }
                return getStatus
            }
            override fun getInputStream() = ByteArrayInputStream(if (requestMethod == "DELETE") ByteArray(0) else payload)
            override fun getHeaderFields() = headers
        } }
        client.importPair(StrictJson.bytes(app.json()))
        rejects("ack-failure") { client.receive() }
        check("inbox-before-ack", durable)
        check("inbox-text", client.inbox().single().message.text == "雪\n")
        check("inbox-reply", client.inbox().single().message.replyTo == "4".repeat(32))
        check("ack-token", ackHeader == token)
        ackStatus = 204
        check("receive-mid", client.receive()!!.mid == mid)
        check("dedup", client.inbox().size == 1)
        val before = acked
        payload = "invalid".toByteArray(); rejects("invalid-head") { client.receive() }; check("invalid-not-acked", acked == before)
        headers = headers + ("ack-token" to listOf("invalid")); rejects("invalid-ack-token") { client.receive() }; check("token-not-acked", acked == before)
        headers = headers + ("ack-token" to listOf(token)) + ("message-id" to listOf("bad")); rejects("invalid-mid") { client.receive() }
        headers = headers + ("message-id" to listOf(mid, mid)); rejects("duplicate-header") { client.receive() }
        payload = ByteArray(65537)
        val oversized = try { client.receive(); null } catch (error: Exception) { error }
        check("bounded-response", oversized is InvalidHeadException && oversized.cause?.message == "relay response exceeds 65536 bytes")
        check("oversized-not-acked", acked == before)
        getStatus = 302; rejects("redirect-rejected") { client.receive() }
        getStatus = 204; payload = ByteArray(0); check("empty-queue", client.receive() == null)
        client.close()
        EndpointClient(store).use { check("inbox-restored", it.inbox().single().mid == mid) }
    }
    @Test fun persistenceFailureStopsClient() {
        val store = Store(); val client = EndpointClient(store) { error("network forbidden") }
        client.importPair(StrictJson.bytes(editor.json())); store.fail = true
        rejects("reservation-save-failure") { client.send(Message("no")) }
        rejects("failed-client-stops") { client.retry() }
        check("failed-save-count", StrictJson.parse(store.bytes!!).get("reserved").intValue() == 0)
        client.close()
        store.fail = false
        val reopened = EndpointClient(store)
        client.close()
        rejects("close-idempotent-lock") { EndpointClient(store) }
        reopened.close()
    }
    @Test fun restartAndEncryptionFailure() {
        val store = Store()
        val initial = EndpointClient(store) { error("offline") }
        initial.importPair(StrictJson.bytes(editor.json()))
        rejects("encryption-failure") { initial.send(Message("\u0000".repeat(8192))) }
        check("encryption-reservation-burned", StrictJson.parse(store.bytes!!).get("reserved").intValue() == 1)
        check("encryption-failure-no-pending", !StrictJson.parse(store.bytes!!).has("pending"))
        rejects("offline-send") { initial.send(Message("persist me")) }
        val pending = StrictJson.parse(store.bytes!!).get("pending") as com.fasterxml.jackson.databind.node.ObjectNode
        val expected = StrictJson.utf8(StrictJson.string(pending, "envelope"))
        initial.close()
        var connection: Connection? = null
        EndpointClient(store) { url -> Connection(url, 201, ByteArray(0), emptyMap()).also { connection = it } }.use {
            check("restart-retry-id", it.retry() == StrictJson.string(pending, "mid"))
            check("restart-exact-bytes", connection!!.posted.toByteArray().contentEquals(expected))
            check("restart-count", StrictJson.parse(store.bytes!!).get("reserved").intValue() == 2)
        }
        val receiveStore = Store(); var deletes = 0
        val mid = "8".repeat(32)
        val payload = StrictJson.utf8(Codec.encode(Codec.key(editor.send.key), Context(editor.pair, editor.send.route, mid, "editor-to-app"), Message("save fails")))
        val headers = mapOf<String?, List<String>>("message-id" to listOf(mid), "ack-token" to listOf("9".repeat(32)), "content-type" to listOf("application/octet-stream"))
        EndpointClient(receiveStore) { url -> object : Connection(url, 200, payload, headers) {
            override fun getResponseCode(): Int { if (requestMethod == "DELETE") deletes++; return super.getResponseCode() }
        } }.use {
            it.importPair(StrictJson.bytes(app.json())); receiveStore.fail = true
            val failure = try { it.receive(); null } catch (error: Exception) { error }
            check("inbox-save-failure", failure is IllegalStateException && failure.message == "disk")
            check("inbox-save-failure-no-ack", deletes == 0)
            rejects("inbox-save-failure-stops-client") { it.inbox() }
        }
    }
    @Test fun directoryCreationDurability() {
        val root = java.nio.file.Files.createTempDirectory("endpoint-directory-")
        try {
            val directory = root.resolve("one/two")
            val synchronized = mutableListOf<java.nio.file.Path>()
            createStateDirectory(directory) { parent ->
                synchronized.add(parent)
                java.nio.channels.FileChannel.open(parent, java.nio.file.StandardOpenOption.READ).use { it.force(true) }
            }
            check("directory-parent-sync", synchronized == listOf(root, root.resolve("one")))
            check("directory-created", java.nio.file.Files.isDirectory(directory))
            check("directory-private", listOf(root.resolve("one"), directory).all {
                java.nio.file.Files.getPosixFilePermissions(it) == java.nio.file.attribute.PosixFilePermissions.fromString("rwx------")
            })
            createStateDirectory(directory) { synchronized.add(it) }
            check("existing-directory-no-create-sync", synchronized == listOf(root, root.resolve("one")))
            val defaultDirectory = root.resolve("default/nested")
            createStateDirectory(defaultDirectory)
            check("default-directory-created", java.nio.file.Files.isDirectory(defaultDirectory))
        } finally {
            java.nio.file.Files.walk(root).use { paths -> paths.sorted(Comparator.reverseOrder()).forEach { java.nio.file.Files.delete(it) } }
        }
    }
    @Test fun counterfactualAssertions() {
        val tests = listOf(::pairingValidation, ::durableSendRetry, ::receiveDurabilityAndInvalidHeads, ::persistenceFailureStopsClient, ::restartAndEncryptionFailure, ::directoryCreationDurability)
        tests.forEach { it() }
        for (label in checked.toList()) {
            inverted = label
            val error = try { tests.forEach { it() }; null } catch (failure: AssertionError) { failure }
            assertTrue("counterfactual did not fire: $label", error?.message == label)
        }
        inverted = null
    }
}
