package straps.message.android

import java.io.ByteArrayOutputStream
import java.io.InputStream
import straps.message.Pairing

object PairingDocument {
    fun read(input: InputStream): ByteArray {
        val output = ByteArrayOutputStream()
        val buffer = ByteArray(4096)
        while (true) {
            val count = input.read(buffer)
            if (count < 0) break
            require(output.size() + count <= 65536) { "Pairing document too large" }
            output.write(buffer, 0, count)
        }
        return output.toByteArray().also { preview(it) }
    }

    fun preview(bytes: ByteArray): Pairing = Pairing.parse(bytes).also {
        require(it.role == "app") { "App pairing required" }
    }
}
