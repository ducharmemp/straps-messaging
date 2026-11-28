package straps.message

import com.fasterxml.jackson.core.JsonFactory
import com.fasterxml.jackson.core.StreamReadFeature
import com.fasterxml.jackson.databind.JsonNode
import com.fasterxml.jackson.databind.ObjectMapper
import com.fasterxml.jackson.databind.node.ObjectNode
import com.nimbusds.jose.EncryptionMethod
import com.nimbusds.jose.JWEAlgorithm
import com.nimbusds.jose.JWEHeader
import com.nimbusds.jose.JWEObject
import com.nimbusds.jose.Payload
import com.nimbusds.jose.crypto.DirectDecrypter
import com.nimbusds.jose.crypto.DirectEncrypter
import java.nio.ByteBuffer
import java.nio.CharBuffer
import java.nio.charset.CodingErrorAction
import java.util.Base64

object StrictJson {
    private val mapper = ObjectMapper(JsonFactory.builder().enable(StreamReadFeature.STRICT_DUPLICATE_DETECTION).build())

    fun utf8(text: String): ByteArray {
        val buffer = Charsets.UTF_8.newEncoder().onMalformedInput(CodingErrorAction.REPORT)
            .onUnmappableCharacter(CodingErrorAction.REPORT).encode(CharBuffer.wrap(text))
        return ByteArray(buffer.remaining()).also { buffer.get(it) }
    }

    fun parse(bytes: ByteArray): ObjectNode {
        val text = Charsets.UTF_8.newDecoder().onMalformedInput(CodingErrorAction.REPORT)
            .onUnmappableCharacter(CodingErrorAction.REPORT).decode(ByteBuffer.wrap(bytes)).toString()
        mapper.factory.createParser(text).use { parser ->
            val node = mapper.readTree<JsonNode>(parser)
            require(node is ObjectNode && parser.nextToken() == null)
            validateStrings(node)
            return node
        }
    }

    private fun validateStrings(node: JsonNode) {
        if (node.isTextual) utf8(node.textValue())
        if (node.isObject) node.fieldNames().forEachRemaining { utf8(it) }
        node.elements().forEachRemaining { validateStrings(it) }
    }

    fun objectNode(): ObjectNode = mapper.createObjectNode()
    fun bytes(node: ObjectNode): ByteArray = utf8(mapper.writeValueAsString(node))
    fun line(node: ObjectNode): String = mapper.writeValueAsString(node)

    fun fields(node: ObjectNode, required: Set<String>, optional: Set<String> = emptySet()) {
        val actual = node.fieldNames().asSequence().toSet()
        require(actual.containsAll(required) && (actual - required - optional).isEmpty())
    }

    fun string(node: ObjectNode, name: String): String {
        val value = node.get(name)
        require(value != null && value.isTextual)
        return value.textValue()
    }
}

private val idPattern = Regex("[0-9a-f]{32}")
private val keyPattern = Regex("[0-9a-fA-F]{64}")

private fun id(value: String): String = value.also { require(idPattern.matches(it)) }

class Context(val pair: String, val route: String, val mid: String, val direction: String) {
    init {
        id(pair)
        id(route)
        id(mid)
        require(direction == "editor-to-app" || direction == "app-to-editor")
    }

    fun json(): ObjectNode = StrictJson.objectNode().put("pair", pair).put("route", route)
        .put("mid", mid).put("direction", direction)

    companion object {
        fun parse(node: ObjectNode): Context {
            StrictJson.fields(node, setOf("pair", "route", "mid", "direction"))
            return Context(StrictJson.string(node, "pair"), StrictJson.string(node, "route"),
                StrictJson.string(node, "mid"), StrictJson.string(node, "direction"))
        }
    }
}

class Message(val text: String, val replyTo: String? = null) {
    init {
        require(StrictJson.utf8(text).size <= 8192)
        replyTo?.let { id(it) }
    }

    fun json(): ObjectNode = StrictJson.objectNode().put("text", text).also { node ->
        replyTo?.let { node.put("reply_to", it) }
    }

    companion object {
        fun parse(node: ObjectNode): Message {
            StrictJson.fields(node, setOf("text"), setOf("reply_to"))
            return Message(StrictJson.string(node, "text"),
                if (node.has("reply_to")) StrictJson.string(node, "reply_to") else null)
        }
    }
}

object Codec {
    fun key(hex: String): ByteArray {
        require(keyPattern.matches(hex))
        return ByteArray(32) { hex.substring(it * 2, it * 2 + 2).toInt(16).toByte() }
    }

    fun encode(key: ByteArray, context: Context, message: Message): String {
        require(key.size == 32)
        val plaintext = StrictJson.bytes(message.json())
        require(plaintext.size <= 49152)
        val header = JWEHeader.Builder(JWEAlgorithm.DIR, EncryptionMethod.A256GCM).customParam("v", 1)
            .customParam("pair", context.pair).customParam("route", context.route)
            .customParam("mid", context.mid).customParam("direction", context.direction).build()
        val jwe = JWEObject(header, Payload(plaintext))
        jwe.encrypt(DirectEncrypter(key))
        return jwe.serialize().also { validateEnvelope(it) }
    }

    fun decode(key: ByteArray, context: Context, envelope: String): Message {
        require(key.size == 32)
        val header = validateEnvelope(envelope)
        val jwe = JWEObject.parse(envelope)
        jwe.decrypt(DirectDecrypter(key))
        val expected = context.json()
        for (field in setOf("pair", "route", "mid", "direction")) require(header.get(field) == expected.get(field))
        val plaintext = jwe.payload.toBytes()
        require(plaintext.size <= 49152)
        return Message.parse(StrictJson.parse(plaintext))
    }

    private fun segment(text: String): ByteArray {
        require(Regex("[A-Za-z0-9_-]*").matches(text))
        val bytes = Base64.getUrlDecoder().decode(text)
        require(Base64.getUrlEncoder().withoutPadding().encodeToString(bytes) == text)
        return bytes
    }

    private fun validateEnvelope(envelope: String): ObjectNode {
        require(envelope.length <= 65536 && envelope.all { it.code < 128 })
        val parts = envelope.split('.')
        require(parts.size == 5 && parts[1].isEmpty())
        val segments = parts.map { segment(it) }
        require(segments[0].size <= 1024 && segments[2].size == 12 && segments[4].size == 16)
        require(segments[3].size <= 49152)
        val header = StrictJson.parse(segments[0])
        StrictJson.fields(header, setOf("alg", "enc", "v", "pair", "route", "mid", "direction"))
        require(StrictJson.string(header, "alg") == "dir" && StrictJson.string(header, "enc") == "A256GCM")
        val version = header.get("v")
        require(version.isIntegralNumber && version.bigIntegerValue() == java.math.BigInteger.ONE)
        Context(StrictJson.string(header, "pair"), StrictJson.string(header, "route"),
            StrictJson.string(header, "mid"), StrictJson.string(header, "direction"))
        return header
    }
}
