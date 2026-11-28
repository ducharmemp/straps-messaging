package straps.message

import org.junit.Assert.assertTrue
import org.junit.Test
import com.nimbusds.jose.EncryptionMethod
import com.nimbusds.jose.JWEAlgorithm
import com.nimbusds.jose.JWEHeader
import com.nimbusds.jose.JWEObject
import com.nimbusds.jose.Payload
import com.nimbusds.jose.crypto.DirectEncrypter
import java.util.Base64
import javax.crypto.Cipher
import javax.crypto.spec.GCMParameterSpec
import javax.crypto.spec.SecretKeySpec

class CodecTest {
    private val key = ByteArray(32) { it.toByte() }
    private val context = Context("a".repeat(32), "b".repeat(32), "c".repeat(32), "editor-to-app")

    private val checked = mutableSetOf<String>()
    private var inverted: String? = null

    @Test fun counterfactualAssertions() {
        val tests = listOf(::roundTripsAndLimits, ::authenticatesAndBindsContext, ::rejectsHeaderAndWireShapes, ::rejectsPayloadAndJsonShapes)
        tests.forEach { it() }
        for (label in checked.toList()) {
            inverted = label
            val failure = try { tests.forEach { it() }; null } catch (error: AssertionError) { error }
            assertTrue("counterfactual did not fire: $label", failure?.message == label)
        }
        inverted = null
    }

    private fun check(label: String, result: Boolean) {
        checked.add(label)
        val invert = inverted == label || System.getProperty("counterfactual") == label
        assertTrue(label, if (invert) !result else result)
    }

    private fun rejects(label: String, action: () -> Unit) {
        val rejected = try { action(); false } catch (_: Exception) { true }
        check(label, rejected)
    }

    private fun b64(bytes: ByteArray): String = Base64.getUrlEncoder().withoutPadding().encodeToString(bytes)
    private fun header(): String = StrictJson.line(context.json().put("alg", "dir").put("enc", "A256GCM").put("v", 1))

    private fun raw(header: ByteArray, plaintext: ByteArray): String {
        val encoded = b64(header)
        val iv = ByteArray(12)
        val cipher = Cipher.getInstance("AES/GCM/NoPadding")
        cipher.init(Cipher.ENCRYPT_MODE, SecretKeySpec(key, "AES"), GCMParameterSpec(128, iv))
        cipher.updateAAD(encoded.toByteArray(Charsets.US_ASCII))
        val output = cipher.doFinal(plaintext)
        return listOf(encoded, "", b64(iv), b64(output.copyOfRange(0, output.size - 16)),
            b64(output.copyOfRange(output.size - 16, output.size))).joinToString(".")
    }

    private fun raw(header: String = header(), plaintext: String = "{\"text\":\"ok\"}"): String =
        raw(header.toByteArray(), plaintext.toByteArray())

    @Test fun roundTripsAndLimits() {
        val message = Message("hello 😀\n", "d".repeat(32))
        val first = Codec.encode(key, context, message)
        val second = Codec.encode(key, context, message)
        val decoded = Codec.decode(key, context, first)
        check("text", decoded.text == message.text)
        check("reply", decoded.replyTo == message.replyTo)
        check("random-iv", first.split('.')[2] != second.split('.')[2])
        check("absent-reply", Codec.decode(key, context, Codec.encode(key, context, Message(""))).replyTo == null)
        val maximum = Message("😀".repeat(2048))
        check("text-boundary", Codec.decode(key, context, Codec.encode(key, context, maximum)).text == maximum.text)
        rejects("text-over", { Message("😀".repeat(2048) + "a") })
        val escaped = Message("\u0000".repeat(8100))
        check("payload-near-boundary", Codec.decode(key, context, Codec.encode(key, context, escaped)).text == escaped.text)
        rejects("payload-over", { Codec.encode(key, context, Message("\u0000".repeat(8191))) })
        rejects("bad-key", { Codec.encode(ByteArray(31), context, message) })
        rejects("bad-id", { Context("A".repeat(32), context.route, context.mid, context.direction) })
        rejects("bad-direction", { Context(context.pair, context.route, context.mid, "other") })
        rejects("bad-reply", { Message("a", "bad") })
        rejects("surrogate-api", { Message("\uD800") })
        val reverse = Context(context.pair, context.route, context.mid, "app-to-editor")
        check("reverse-direction", Codec.decode(key, reverse, Codec.encode(key, reverse, message)).text == message.text)
    }

    @Test fun authenticatesAndBindsContext() {
        val encoded = Codec.encode(key, context, Message("ok"))
        rejects("wrong-key", { Codec.decode(ByteArray(32), context, encoded) })
        for (field in listOf("pair", "route", "mid", "direction")) {
            val changed = context.json().put(field, if (field == "direction") "app-to-editor" else "d".repeat(32))
            rejects("context-$field", { Codec.decode(key, Context.parse(changed), encoded) })
        }
        for (index in listOf(0, 2, 3, 4)) {
            val parts = encoded.split('.').toMutableList()
            val bytes = Base64.getUrlDecoder().decode(parts[index])
            bytes[bytes.lastIndex] = (bytes.last().toInt() xor 1).toByte()
            parts[index] = b64(bytes)
            rejects("tamper-$index", { Codec.decode(key, context, parts.joinToString(".")) })
        }
    }

    @Test fun rejectsHeaderAndWireShapes() {
        val h = header()
        val cases = linkedMapOf(
            "unknown-header" to h.dropLast(1) + ",\"zip\":\"DEF\"}",
            "duplicate-header" to h.dropLast(1) + ",\"v\":1}",
            "float-version" to h.replace("\"v\":1", "\"v\":1.0"),
            "string-version" to h.replace("\"v\":1", "\"v\":\"1\""),
            "wrong-version" to h.replace("\"v\":1", "\"v\":2"),
            "null-header" to h.replace("\"dir\"", "null"),
            "wrong-alg" to h.replace("\"dir\"", "\"A256KW\""),
            "wrong-enc" to h.replace("\"A256GCM\"", "\"A128GCM\""),
            "missing-header" to h.replace(",\"v\":1", ""),
            "oversize-header" to h + " ".repeat(1025),
            "surrogate-header" to h.replace(context.pair, "\\uD800"),
        )
        for ((label, value) in cases) rejects(label, { Codec.decode(key, context, raw(value)) })
        rejects("utf8-header", { Codec.decode(key, context, raw(byteArrayOf(0xc0.toByte(), 0x80.toByte()), "{}".toByteArray())) })
        val valid = raw()
        val parts = valid.split('.')
        val shapes = linkedMapOf(
            "wire-over" to "a".repeat(65537),
            "segment-count" to "$valid.",
            "encrypted-key" to parts.toMutableList().also { it[1] = "AA" }.joinToString("."),
            "padding" to parts.toMutableList().also { it[2] += "=" }.joinToString("."),
            "iv-size" to parts.toMutableList().also { it[2] = "AA" }.joinToString("."),
            "tag-size" to parts.toMutableList().also { it[4] = "AA" }.joinToString("."),
            "noncanonical" to parts.toMutableList().also { it[4] = it[4].dropLast(1) + if (it[4].last() == 'A') "B" else "R" }.joinToString("."),
            "wire-nonascii" to "é$valid",
            "segment-alphabet" to parts.toMutableList().also { it[2] = "+".repeat(16) }.joinToString("."),
        )
        for ((label, value) in shapes) rejects(label, { Codec.decode(key, context, value) })
        val padded = h + " ".repeat(1024 - h.toByteArray().size)
        check("header-boundary", Codec.decode(key, context, raw(padded)).text == "ok")
    }

    @Test fun rejectsPayloadAndJsonShapes() {
        val cases = linkedMapOf(
            "unknown-payload" to "{\"text\":\"a\",\"extra\":1}",
            "duplicate-payload" to "{\"text\":\"a\",\"text\":\"b\"}",
            "null-reply" to "{\"text\":\"a\",\"reply_to\":null}",
            "null-text" to "{\"text\":null}",
            "nonstring-text" to "{\"text\":1}",
            "missing-text" to "{}",
            "array-payload" to "[]",
            "trailing-json" to "{\"text\":\"a\"}{}",
            "surrogate-payload" to "{\"text\":\"\\uD800\"}",
            "decoded-text-over" to "{\"text\":\"${"a".repeat(8193)}\"}",
            "decoded-payload-over" to "{\"text\":\"a\"}" + " ".repeat(49152),
        )
        for ((label, value) in cases) rejects(label, { Codec.decode(key, context, raw(plaintext = value)) })
        rejects("utf8-payload", { Codec.decode(key, context, raw(header().toByteArray(), byteArrayOf(0xff.toByte()))) })
        val minimal = "{\"text\":\"ok\"}"
        rejects("conjunctive-wire-limit", { Codec.decode(key, context, raw(plaintext = minimal + " ".repeat(49152 - minimal.length))) })
        rejects("duplicate-json", { StrictJson.parse("{\"a\":1,\"a\":2}".toByteArray()) })
        rejects("unknown-context", { Context.parse(context.json().put("extra", "x")) })
    }
}
