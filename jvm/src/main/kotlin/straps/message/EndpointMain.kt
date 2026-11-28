package straps.message

import java.nio.ByteBuffer
import java.nio.channels.FileChannel
import java.nio.file.Files
import java.nio.file.Path
import java.nio.file.StandardCopyOption
import java.nio.file.StandardOpenOption
import java.nio.file.attribute.PosixFilePermissions
import kotlin.system.exitProcess

private class FileEndpointStore(private val directory: Path) : EndpointStore {
    private val state = directory.resolve("state.json")
    override fun load(): ByteArray? {
        if (!Files.exists(state)) return null
        val bytes = Files.readAllBytes(state)
        FileChannel.open(directory, StandardOpenOption.READ).use { it.force(true) }
        return bytes
    }
    override fun save(state: ByteArray) {
        val temporary = Files.createTempFile(directory, "state-", ".tmp", PosixFilePermissions.asFileAttribute(PosixFilePermissions.fromString("rw-------")))
        try {
            FileChannel.open(temporary, StandardOpenOption.WRITE).use { channel ->
                val buffer = ByteBuffer.wrap(state)
                while (buffer.hasRemaining()) channel.write(buffer)
                channel.force(true)
            }
            Files.move(temporary, this.state, StandardCopyOption.ATOMIC_MOVE, StandardCopyOption.REPLACE_EXISTING)
            FileChannel.open(directory, StandardOpenOption.READ).use { it.force(true) }
        } finally { Files.deleteIfExists(temporary) }
    }
}

internal fun createStateDirectory(directory: Path, synchronize: (Path) -> Unit = { path ->
    FileChannel.open(path, StandardOpenOption.READ).use { it.force(true) }
}) {
    val missing = mutableListOf<Path>()
    var ancestor = directory.toAbsolutePath().normalize()
    while (!Files.exists(ancestor)) { missing.add(ancestor); ancestor = ancestor.parent }
    require(Files.isDirectory(ancestor))
    for (path in missing.asReversed()) {
        Files.createDirectory(path, PosixFilePermissions.asFileAttribute(PosixFilePermissions.fromString("rwx------")))
        synchronize(path.parent)
    }
}

fun main(args: Array<String>) {
    try {
        require(args.size == 3 && args[0] == "--state" && args[2] in setOf("init", "send", "retry", "receive", "inbox"))
        val directory = Path.of(args[1]).toAbsolutePath()
        createStateDirectory(directory)
        FileChannel.open(directory.resolve("lock"), StandardOpenOption.CREATE, StandardOpenOption.WRITE).use { channel ->
            channel.tryLock().use { lock ->
                require(lock != null) { "state already in use" }
                EndpointClient(FileEndpointStore(directory)).use { client ->
                    val output = when (args[2]) {
                        "init" -> { val bytes = System.`in`.readNBytes(65537); require(bytes.size <= 65536); client.importPair(bytes); "null" }
                        "send" -> {
                            val bytes = System.`in`.readNBytes(65537); require(bytes.size <= 65536)
                            "\"${client.send(Message.parse(StrictJson.parse(bytes)))}\""
                        }
                        "retry" -> client.retry()?.let { "\"$it\"" } ?: "null"
                        else -> {
                            if (args[2] == "receive") client.receive()
                            client.inbox().joinToString(prefix = "[", postfix = "]") { entry ->
                                StrictJson.line(entry.message.json().put("mid", entry.mid))
                            }
                        }
                    }
                    println(output)
                }
            }
        }
    } catch (error: Exception) {
        System.err.println(error.message ?: "endpoint operation failed")
        exitProcess(1)
    }
}
