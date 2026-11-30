package org.gallery.android.core.crypto

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertThrows
import org.junit.Assert.assertTrue
import org.junit.Test
import java.io.ByteArrayInputStream
import java.io.InputStream
import java.security.MessageDigest
import kotlin.random.Random

class HashingTest {
    @Test
    fun `known vectors as lowercase hex`() {
        assertEquals(
            ContentDigest("e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855", 0),
            Hashing.sha256(ByteArrayInputStream(ByteArray(0))),
        )
        assertEquals(
            ContentDigest("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad", 3),
            Hashing.sha256(ByteArrayInputStream("abc".toByteArray())),
        )
        assertTrue(Hex.isSha256("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"))
        assertFalse(Hex.isSha256("BA7816BF8F01CFEA414140DE5DAE2223B00361A396177A9CB410FF61F20015AD"))
    }

    /** Returns at most a few random bytes per read, to cross buffer boundaries oddly. */
    private class Dribble(private val data: ByteArray, private val rnd: Random) : InputStream() {
        private var pos = 0
        override fun read(): Int = if (pos < data.size) data[pos++].toInt() and 0xff else -1
        override fun read(b: ByteArray, off: Int, len: Int): Int {
            if (pos >= data.size) return -1
            val n = minOf(len, data.size - pos, 1 + rnd.nextInt(70_000))
            System.arraycopy(data, pos, b, off, n)
            pos += n
            return n
        }
    }

    @Test
    fun `streaming hash equals one-shot digest for large odd-sized input`() {
        val rnd = Random(42)
        val data = ByteArray(3 * Hashing.BUFFER_SIZE + 12345).also(rnd::nextBytes)
        val expected = Hex.encode(MessageDigest.getInstance("SHA-256").digest(data))
        var progress = 0L
        val d = Hashing.sha256(Dribble(data, rnd), onProgress = { progress = it })
        assertEquals(expected, d.sha256)
        assertEquals(data.size.toLong(), d.size)
        assertEquals(data.size.toLong(), progress)
    }

    @Test
    fun `hashing stops when asked`() {
        var reads = 0
        assertThrows(Hashing.HashCancelledException::class.java) {
            Hashing.sha256(ByteArrayInputStream(ByteArray(10 * Hashing.BUFFER_SIZE)), shouldContinue = { reads++ < 2 })
        }
    }
}
