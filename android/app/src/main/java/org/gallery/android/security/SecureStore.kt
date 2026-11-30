package org.gallery.android.security

import android.content.Context
import android.security.keystore.KeyGenParameterSpec
import android.security.keystore.KeyProperties
import android.util.Log
import kotlinx.serialization.SerialName
import kotlinx.serialization.Serializable
import kotlinx.serialization.SerializationException
import org.gallery.android.core.api.WireJson
import java.io.File
import java.io.IOException
import java.security.GeneralSecurityException
import java.security.KeyStore
import javax.crypto.Cipher
import javax.crypto.KeyGenerator
import javax.crypto.SecretKey
import javax.crypto.spec.GCMParameterSpec

/** What the app needs to talk to its server after pairing. */
@Serializable
data class PairingState(
    @SerialName("origin") val origin: String,
    @SerialName("device_id") val deviceId: Long,
    @SerialName("key_alias") val keyAlias: String,
    @SerialName("username") val username: String,
    @SerialName("display_name") val displayName: String,
    @SerialName("scopes") val scopes: List<String>,
    @SerialName("paired_at") val pairedAt: Long,
)

/**
 * Pairing state encrypted with an AES-256-GCM key held in Android Keystore, stored in
 * `noBackupFilesDir` (never part of a backup: the device key cannot be restored anyway).
 * The format is `version(1) || iv(12) || ciphertext+tag`.
 */
class SecureStore(context: Context) {
    private val file = File(context.noBackupFilesDir, "pairing.bin")
    private val lock = Any()

    fun load(): PairingState? = synchronized(lock) {
        if (!file.exists()) return null
        try {
            val blob = file.readBytes()
            if (blob.size < 1 + IV_BYTES + 16 || blob[0] != FORMAT_VERSION) return null
            val cipher = Cipher.getInstance(TRANSFORMATION)
            cipher.init(Cipher.DECRYPT_MODE, key(create = false) ?: return null,
                GCMParameterSpec(TAG_BITS, blob, 1, IV_BYTES))
            val plain = cipher.doFinal(blob, 1 + IV_BYTES, blob.size - 1 - IV_BYTES)
            WireJson.decodeFromString(PairingState.serializer(), plain.toString(Charsets.UTF_8))
        } catch (e: GeneralSecurityException) {
            Log.w(TAG, "pairing state cannot be decrypted", e)
            null
        } catch (e: IOException) {
            Log.w(TAG, "pairing state unreadable", e)
            null
        } catch (e: SerializationException) {
            Log.w(TAG, "pairing state malformed", e)
            null
        }
    }

    fun save(state: PairingState) = synchronized(lock) {
        val cipher = Cipher.getInstance(TRANSFORMATION)
        cipher.init(Cipher.ENCRYPT_MODE, key(create = true))
        val iv = cipher.iv
        check(iv.size == IV_BYTES) { "unexpected GCM IV size" }
        val ct = cipher.doFinal(WireJson.encodeToString(PairingState.serializer(), state).toByteArray(Charsets.UTF_8))
        val tmp = File(file.parentFile, file.name + ".tmp")
        tmp.writeBytes(byteArrayOf(FORMAT_VERSION) + iv + ct)
        if (!tmp.renameTo(file)) throw IOException("cannot replace ${file.name}")
    }

    fun clear() = synchronized(lock) {
        file.delete()
        val ks = KeyStore.getInstance(ANDROID_KEYSTORE).apply { load(null) }
        if (ks.containsAlias(KEY_ALIAS)) ks.deleteEntry(KEY_ALIAS)
    }

    private fun key(create: Boolean): SecretKey? {
        val ks = KeyStore.getInstance(ANDROID_KEYSTORE).apply { load(null) }
        (ks.getKey(KEY_ALIAS, null) as? SecretKey)?.let { return it }
        if (!create) return null
        val spec = KeyGenParameterSpec.Builder(KEY_ALIAS, KeyProperties.PURPOSE_ENCRYPT or KeyProperties.PURPOSE_DECRYPT)
            .setBlockModes(KeyProperties.BLOCK_MODE_GCM)
            .setEncryptionPaddings(KeyProperties.ENCRYPTION_PADDING_NONE)
            .setKeySize(256)
            .build()
        return KeyGenerator.getInstance(KeyProperties.KEY_ALGORITHM_AES, ANDROID_KEYSTORE).run {
            init(spec)
            generateKey()
        }
    }

    companion object {
        private const val TAG = "SecureStore"
        private const val ANDROID_KEYSTORE = "AndroidKeyStore"
        private const val KEY_ALIAS = "gallery_state_key"
        private const val TRANSFORMATION = "AES/GCM/NoPadding"
        private const val IV_BYTES = 12
        private const val TAG_BITS = 128
        private const val FORMAT_VERSION: Byte = 1
    }
}
