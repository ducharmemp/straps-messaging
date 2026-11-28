package straps.message

import com.fasterxml.jackson.databind.node.ObjectNode
import kotlin.system.exitProcess

fun main(args: Array<String>) {
    try {
        require(args.size == 1 && args[0] in setOf("encode", "decode"))
        val input = System.`in`.readNBytes(131073)
        require(input.size <= 131072)
        val request = StrictJson.parse(input)
        val operation = args[0]
        StrictJson.fields(request, setOf("key", "context", if (operation == "encode") "payload" else "envelope"))
        val key = Codec.key(StrictJson.string(request, "key"))
        val contextNode = request.get("context")
        require(contextNode is ObjectNode)
        val context = Context.parse(contextNode)
        val output = if (operation == "encode") {
            val payload = request.get("payload")
            require(payload is ObjectNode)
            Codec.encode(key, context, Message.parse(payload))
        } else {
            StrictJson.line(Codec.decode(key, context, StrictJson.string(request, "envelope")).json())
        }
        println(output)
    } catch (_: Exception) {
        System.err.println("invalid request")
        exitProcess(1)
    }
}
