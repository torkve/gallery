package org.gallery.android.core.crypto

import java.io.InputStream
import java.security.MessageDigest

/** Result of hashing a whole file: lowercase hex SHA-256 and the exact byte count. */
data class ContentDigest(val sha256: String, val size: Long)

object Hashing {
    const val BUFFER_SIZE = 256 * 1024

    class HashCancelledException : Exception("hashing cancelled")

    /**
     * Streams [input] through SHA-256 without holding it in memory. [shouldContinue] is
     * polled between buffers so a stopped worker does not hash a 4 GB video to the end.
     */
    fun sha256(
        input: InputStream,
        shouldContinue: () -> Boolean = { true },
        onProgress: (Long) -> Unit = {},
    ): ContentDigest {
        val md = MessageDigest.getInstance("SHA-256")
        val buf = ByteArray(BUFFER_SIZE)
        var total = 0L
        while (true) {
            if (!shouldContinue()) throw HashCancelledException()
            val n = input.read(buf)
            if (n < 0) break
            if (n == 0) continue
            md.update(buf, 0, n)
            total += n
            onProgress(total)
        }
        return ContentDigest(Hex.encode(md.digest()), total)
    }

    fun sha256(bytes: ByteArray): ByteArray = MessageDigest.getInstance("SHA-256").digest(bytes)
}
