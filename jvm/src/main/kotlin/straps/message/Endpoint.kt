package straps.message

import com.fasterxml.jackson.databind.node.ObjectNode
import java.io.ByteArrayOutputStream
import java.net.URI
import java.net.URL
import java.security.SecureRandom
import java.util.Collections
import java.util.IdentityHashMap
import javax.net.ssl.HttpsURLConnection

private fun hex(value: String, size: Int): String = value.also { require(Regex("[0-9a-f]{$size}").matches(it)) }
private fun objectField(node: ObjectNode, field: String): ObjectNode = node.get(field).also { require(it is ObjectNode) } as ObjectNode
private fun version(node: ObjectNode) { require(node.get("v")?.isIntegralNumber == true && node.get("v").bigIntegerValue() == java.math.BigInteger.ONE) }

data class Credentials(val route: String, val token: String, val key: String) {
    init { hex(route, 32); hex(token, 64); hex(key, 64) }
    internal fun json(): ObjectNode = StrictJson.objectNode().put("route", route).put("token", token).put("key", key)
    companion object {
        internal fun parse(node: ObjectNode): Credentials {
            StrictJson.fields(node, setOf("route", "token", "key"))
            return Credentials(StrictJson.string(node, "route"), StrictJson.string(node, "token"), StrictJson.string(node, "key"))
        }
    }
}

data class Pairing(val role: String, val origin: String, val pair: String, val send: Credentials, val receive: Credentials) {
    init {
        require(role == "editor" || role == "app")
        hex(pair, 32)
        val uri = URI(origin)
        require(uri.scheme == "https" && uri.host != null && uri.host.isNotEmpty())
        require(uri.host == uri.host.lowercase() && (uri.port == -1 || uri.port in 1..65535 && uri.port != 443))
        require(uri.rawUserInfo == null && uri.rawQuery == null && uri.rawFragment == null && uri.rawPath.isNullOrEmpty())
        require(URI("https", null, uri.host, uri.port, null, null, null).toASCIIString() == origin)
        require(send.route != receive.route && send.key != receive.key && send.token != receive.token)
    }
    internal fun json(): ObjectNode = StrictJson.objectNode().put("v", 1).put("role", role).put("origin", origin).put("pair", pair)
        .set<ObjectNode>("send", send.json()).set<ObjectNode>("receive", receive.json())
    companion object {
        fun parse(bytes: ByteArray): Pairing {
            require(bytes.size <= 65536)
            val node = StrictJson.parse(bytes)
            StrictJson.fields(node, setOf("v", "role", "origin", "pair", "send", "receive")); version(node)
            return Pairing(StrictJson.string(node, "role"), StrictJson.string(node, "origin"), StrictJson.string(node, "pair"),
                Credentials.parse(objectField(node, "send")), Credentials.parse(objectField(node, "receive")))
        }
    }
}

interface EndpointStore {
    fun load(): ByteArray?
    fun save(state: ByteArray)
}

data class InboxEntry(val mid: String, val message: Message)
class InvalidHeadException(cause: Exception) : Exception("invalid queue head; left queued for manual action", cause)
class RelayException(val status: Int) : Exception("relay HTTP status $status")

class EndpointClient private constructor(private val store: EndpointStore, private val connect: (URL) -> HttpsURLConnection, marker: Boolean) : AutoCloseable {
    constructor(store: EndpointStore) : this(store, { it.openConnection() as HttpsURLConnection }, true)
    internal constructor(store: EndpointStore, connect: (URL) -> HttpsURLConnection) : this(store, connect, true)
    private var state: ObjectNode? = null
    private var closed = false
    private var released = false
    init {
        require(marker)
        synchronized(active) { require(active.add(store)) { "store already has an active client" } }
        try { state = store.load()?.let { validateState(it) } } catch (error: Exception) { synchronized(active) { active.remove(store) }; throw error }
    }
    @Synchronized override fun close() {
        closed = true
        if (!released) { released = true; synchronized(active) { active.remove(store) } }
    }
    private fun open() { check(!closed) { "client closed or persistence failed" } }
    @Synchronized fun pairing(): Pairing? { open(); return state?.let { Pairing.parse(StrictJson.bytes(objectField(it, "pairing"))) } }
    @Synchronized fun importPair(bytes: ByteArray): Pairing {
        open(); require(state == null) { "pair replacement forbidden; use a fresh state" }
        val pair = Pairing.parse(bytes)
        val next = StrictJson.objectNode().put("v", 1).put("reserved", 0)
        next.set<ObjectNode>("pairing", pair.json()); next.putArray("inbox")
        persist(next)
        return pair
    }
    private fun persist(next: ObjectNode) {
        try { store.save(StrictJson.bytes(next)); state = next } catch (error: Exception) { closed = true; throw error }
    }
    private fun current(): ObjectNode { open(); return requireNotNull(state) { "pair not imported" } }
    private fun direction(pair: Pairing, sending: Boolean): String = if ((pair.role == "editor") == sending) "editor-to-app" else "app-to-editor"
    @Synchronized fun send(message: Message): String {
        val old = current(); require(!old.has("pending")) { "retry pending send first" }
        val pair = pairing()!!
        val count = old.get("reserved").longValue(); require(count < 1048576) { "direction key reservation limit reached" }
        val reserved = old.deepCopy().put("reserved", count + 1)
        persist(reserved)
        val mid = ByteArray(16).also { random.nextBytes(it) }.joinToString("") { "%02x".format(it.toInt() and 255) }
        val envelope = Codec.encode(Codec.key(pair.send.key), Context(pair.pair, pair.send.route, mid, direction(pair, true)), message)
        val pending = reserved.deepCopy()
        pending.set<ObjectNode>("pending", StrictJson.objectNode().put("mid", mid).put("envelope", envelope))
        persist(pending)
        return retry()!!
    }
    @Synchronized fun retry(): String? {
        val old = current(); if (!old.has("pending")) return null
        val pair = pairing()!!; val pending = objectField(old, "pending"); val mid = StrictJson.string(pending, "mid")
        request(pair, pair.send, "POST", "/$mid", StrictJson.utf8(StrictJson.string(pending, "envelope")))
        val next = old.deepCopy(); next.remove("pending"); persist(next)
        return mid
    }
    @Synchronized fun inbox(): List<InboxEntry> = current().get("inbox").map {
        InboxEntry(StrictJson.string(it as ObjectNode, "mid"), Message.parse(objectField(it, "message")))
    }
    @Synchronized fun receive(): InboxEntry? {
        val old = current(); val pair = pairing()!!
        val response = request(pair, pair.receive, "GET")
        if (response.status == 204) return null
        val entry: InboxEntry
        val token: String
        try {
            val mid = hex(response.header("message-id"), 32); token = hex(response.header("ack-token"), 32)
            require(response.header("content-type") == "application/octet-stream")
            require(response.body.all { it.toInt() in 0..127 })
            val message = Codec.decode(Codec.key(pair.receive.key), Context(pair.pair, pair.receive.route, mid, direction(pair, false)), response.body.toString(Charsets.US_ASCII))
            entry = InboxEntry(mid, message)
            val existing = inbox().find { it.mid == mid }
            if (existing != null) require(StrictJson.bytes(existing.message.json()).contentEquals(StrictJson.bytes(message.json())))
        } catch (error: Exception) { throw InvalidHeadException(error) }
        if (inbox().none { it.mid == entry.mid }) {
            val next = old.deepCopy()
            (next.get("inbox") as com.fasterxml.jackson.databind.node.ArrayNode).add(StrictJson.objectNode().put("mid", entry.mid).set<ObjectNode>("message", entry.message.json()))
            persist(next)
        }
        request(pair, pair.receive, "DELETE", ack = token)
        return entry
    }
    private data class Response(val status: Int, val body: ByteArray, val headers: Map<String?, List<String>>) {
        fun header(name: String): String {
            val values = headers.entries.filter { it.key?.equals(name, true) == true }.flatMap { it.value }
            require(values.size == 1); return values.single()
        }
    }
    private fun request(pair: Pairing, credentials: Credentials, method: String, suffix: String = "", body: ByteArray? = null, ack: String? = null): Response {
        val connection = connect(URL("${pair.origin}/v1/mailboxes/${credentials.route}$suffix"))
        try {
            connection.instanceFollowRedirects = false
            connection.connectTimeout = 10000; connection.readTimeout = 10000
            connection.requestMethod = method
            connection.setRequestProperty("Authorization", "Bearer ${credentials.token}")
            ack?.let { connection.setRequestProperty("Ack-Token", it) }
            if (body != null) {
                connection.setRequestProperty("Content-Type", "application/octet-stream")
                connection.doOutput = true; connection.setFixedLengthStreamingMode(body.size)
                connection.outputStream.use { it.write(body) }
            }
            val status = connection.responseCode
            val accepted = when (method) { "POST" -> status == 201 || status == 204; "GET" -> status == 200 || status == 204; else -> status == 204 }
            if (!accepted) throw RelayException(status)
            val output = ByteArrayOutputStream()
            connection.inputStream.use { input ->
                val buffer = ByteArray(4096)
                while (true) {
                    val count = input.read(buffer); if (count == -1) break
                    if (output.size() + count > 65536) {
                        val error = IllegalArgumentException("relay response exceeds 65536 bytes")
                        if (method == "GET" && status == 200) throw InvalidHeadException(error)
                        throw error
                    }
                    output.write(buffer, 0, count)
                }
            }
            return Response(status, output.toByteArray(), connection.headerFields)
        } finally { connection.disconnect() }
    }
    private fun validateState(bytes: ByteArray): ObjectNode {
        val node = StrictJson.parse(bytes)
        StrictJson.fields(node, setOf("v", "pairing", "reserved", "inbox"), setOf("pending")); version(node)
        val pair = Pairing.parse(StrictJson.bytes(objectField(node, "pairing")))
        val count = node.get("reserved"); require(count.isIntegralNumber && count.bigIntegerValue() >= java.math.BigInteger.ZERO && count.bigIntegerValue() <= java.math.BigInteger.valueOf(1048576))
        val inbox = node.get("inbox"); require(inbox.isArray)
        val seen = mutableSetOf<String>()
        inbox.forEach { item ->
            require(item is ObjectNode); StrictJson.fields(item, setOf("mid", "message"))
            require(seen.add(hex(StrictJson.string(item, "mid"), 32))); Message.parse(objectField(item, "message"))
        }
        if (node.has("pending")) {
            require(count.longValue() > 0)
            val pending = objectField(node, "pending"); StrictJson.fields(pending, setOf("mid", "envelope"))
            val mid = hex(StrictJson.string(pending, "mid"), 32)
            Codec.decode(Codec.key(pair.send.key), Context(pair.pair, pair.send.route, mid, direction(pair, true)), StrictJson.string(pending, "envelope"))
        }
        return node
    }
    companion object {
        private val random = SecureRandom()
        private val active = Collections.newSetFromMap(IdentityHashMap<EndpointStore, Boolean>())
    }
}
