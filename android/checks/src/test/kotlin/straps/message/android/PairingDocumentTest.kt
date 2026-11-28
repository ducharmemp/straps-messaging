package straps.message.android

import org.junit.Assert.*
import org.junit.Test
import straps.message.StrictJson

class PairingDocumentTest {
    private fun bytes(role: String = "app", origin: String = "https://relay.example"): ByteArray = StrictJson.utf8("""{"v":1,"role":"$role","origin":"$origin","pair":"${"a".repeat(32)}","send":{"route":"${"b".repeat(32)}","token":"${"c".repeat(64)}","key":"${"d".repeat(64)}"},"receive":{"route":"${"e".repeat(32)}","token":"${"f".repeat(64)}","key":"${"0".repeat(64)}"}}""")
    private fun checked(name: String, value: Boolean) {
        assertTrue(name, if (System.getProperty("counterfactual") == name) !value else value)
    }
    private fun rejected(bytes: ByteArray): Boolean = runCatching { PairingDocument.read(bytes.inputStream()) }.isFailure

    @Test fun importContract() {
        val bytes = bytes()
        checked("bytes", PairingDocument.read(bytes.inputStream()).contentEquals(bytes))
        checked("pair", PairingDocument.preview(bytes).pair == "a".repeat(32))
        checked("origin", PairingDocument.preview(bytes).origin == "https://relay.example")
        checked("role", rejected(bytes("editor")))
        checked("https", rejected(bytes(origin = "http://relay.example")))
        checked("limit", rejected(ByteArray(65537) { 32 }))
        checked("malformed", rejected("{}".toByteArray()))
    }
}
