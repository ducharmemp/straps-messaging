package straps.message.android

import android.content.Context
import android.security.keystore.KeyGenParameterSpec
import android.security.keystore.KeyProperties
import android.system.Os
import android.system.OsConstants
import android.util.AtomicFile
import java.io.File
import java.security.KeyStore
import javax.crypto.Cipher
import javax.crypto.KeyGenerator
import javax.crypto.SecretKey
import javax.crypto.spec.GCMParameterSpec

class WrappedState(context: Context) {
    private val directory = context.noBackupFilesDir
    private val file = AtomicFile(File(directory, "endpoint.bin"))
    private val alias = "straps.message.state.v1"
    private val aad = "straps.message.android.state.v1".toByteArray(Charsets.UTF_8)

    @Synchronized
    fun exists(): Boolean = file.baseFile.exists() || File(directory, "endpoint.bin.bak").exists()

    private fun key(create: Boolean): SecretKey {
        val store = KeyStore.getInstance("AndroidKeyStore").apply { load(null) }
        (store.getKey(alias, null) as? SecretKey)?.let { return it }
        check(create && !exists()) { "State key unavailable; provision a fresh pair after clearing app data" }
        return KeyGenerator.getInstance(KeyProperties.KEY_ALGORITHM_AES, "AndroidKeyStore").apply {
            init(KeyGenParameterSpec.Builder(alias, KeyProperties.PURPOSE_ENCRYPT or KeyProperties.PURPOSE_DECRYPT)
                .setBlockModes(KeyProperties.BLOCK_MODE_GCM).setEncryptionPaddings(KeyProperties.ENCRYPTION_PADDING_NONE)
                .setKeySize(256).setRandomizedEncryptionRequired(true).build())
        }.generateKey()
    }

    @Synchronized
    fun load(): ByteArray? {
        if (!exists()) {
            val store = KeyStore.getInstance("AndroidKeyStore").apply { load(null) }
            check(!store.containsAlias(alias)) { "State missing for existing key; provision a fresh pair after clearing app data" }
            return null
        }
        val bytes = file.openRead().use { it.readBytes() }
        require(bytes.size >= 29 && bytes[0] == 1.toByte()) { "Invalid wrapped state" }
        syncDirectory()
        return Cipher.getInstance("AES/GCM/NoPadding").run {
            init(Cipher.DECRYPT_MODE, key(false), GCMParameterSpec(128, bytes.copyOfRange(1, 13)))
            updateAAD(aad)
            doFinal(bytes.copyOfRange(13, bytes.size))
        }
    }

    @Synchronized
    fun save(bytes: ByteArray) {
        val cipher = Cipher.getInstance("AES/GCM/NoPadding")
        cipher.init(Cipher.ENCRYPT_MODE, key(true))
        cipher.updateAAD(aad)
        val wrapped = byteArrayOf(1) + cipher.iv + cipher.doFinal(bytes)
        val output = file.startWrite()
        try {
            output.write(wrapped)
            output.fd.sync()
            file.finishWrite(output)
        } catch (failure: Throwable) {
            file.failWrite(output)
            throw failure
        }
        check(file.openRead().use { it.readBytes() }.contentEquals(wrapped)) { "Atomic state replacement failed" }
        syncDirectory()
    }

    private fun syncDirectory() {
        val descriptor = Os.open(directory.path, OsConstants.O_RDONLY, 0)
        try { Os.fsync(descriptor) } finally { Os.close(descriptor) }
    }
}
