package org.gallery.android.core.crypto

import java.util.Base64

/** RFC 4648 §5 base64url without padding (PROTOCOL.md §0). */
object Base64Url {
    private val encoder = Base64.getUrlEncoder().withoutPadding()
    private val decoder = Base64.getUrlDecoder()

    fun encode(bytes: ByteArray): String = encoder.encodeToString(bytes)

    /** Decodes unpadded base64url; returns null on malformed input or padding. */
    fun decode(text: String): ByteArray? {
        if (text.contains('=')) return null
        return try {
            decoder.decode(text)
        } catch (_: IllegalArgumentException) {
            null
        }
    }
}

/** Lowercase hex, as SHA-256 digests travel on the wire. */
object Hex {
    private const val DIGITS = "0123456789abcdef"

    fun encode(bytes: ByteArray): String {
        val out = CharArray(bytes.size * 2)
        for (i in bytes.indices) {
            val v = bytes[i].toInt() and 0xff
            out[2 * i] = DIGITS[v ushr 4]
            out[2 * i + 1] = DIGITS[v and 0x0f]
        }
        return String(out)
    }

    fun isSha256(text: String): Boolean =
        text.length == 64 && text.all { it in '0'..'9' || it in 'a'..'f' }
}
