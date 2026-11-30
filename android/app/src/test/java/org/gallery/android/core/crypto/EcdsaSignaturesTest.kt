package org.gallery.android.core.crypto

import org.gallery.android.testing.SoftwareDeviceKey
import org.junit.Assert.assertArrayEquals
import org.junit.Assert.assertEquals
import org.junit.Assert.assertThrows
import org.junit.Assert.assertTrue
import org.junit.Test
import java.math.BigInteger
import java.security.interfaces.ECPublicKey

class EcdsaSignaturesTest {
    private fun derOf(r: ByteArray, s: ByteArray): ByteArray {
        val body = byteArrayOf(0x02, r.size.toByte()) + r + byteArrayOf(0x02, s.size.toByte()) + s
        return byteArrayOf(0x30, body.size.toByte()) + body
    }

    @Test
    fun `JCA DER signatures convert to raw R and S that an independent ES256 verifier accepts`() {
        val key = SoftwareDeviceKey()
        val pub = key.pair.public as ECPublicKey
        repeat(300) { i ->
            val msg = "message $i".toByteArray()
            val der = key.signDer(msg)
            val raw = EcdsaSignatures.derToRaw(der)
            assertEquals(64, raw.size)
            assertTrue("signature $i", SoftwareDeviceKey.verifyRaw(pub, msg, raw))
            // low-S normalisation
            val s = BigInteger(1, raw.copyOfRange(32, 64))
            assertTrue(s <= EcdsaSignatures.P256_ORDER.shiftRight(1))
        }
    }

    @Test
    fun `raw to DER round trip is strict DER`() {
        val key = SoftwareDeviceKey()
        repeat(100) { i ->
            val der = key.signDer("m$i".toByteArray())
            val raw = EcdsaSignatures.derToRaw(der, normalizeLowS = false)
            assertArrayEquals(der, EcdsaSignatures.rawToDer(raw))
        }
    }

    @Test
    fun `short and 0x00-prefixed integers are padded to 32 bytes`() {
        val r31 = ByteArray(31) { (it + 1).toByte() } // 31-byte R (leading zero byte omitted)
        val s33 = byteArrayOf(0) + ByteArray(32) { 0x80.toByte() } // high bit set → DER 0x00 prefix
        val raw = EcdsaSignatures.derToRaw(derOf(r31, s33), normalizeLowS = false)
        assertEquals(0, raw[0].toInt())
        assertArrayEquals(r31, raw.copyOfRange(1, 32))
        assertArrayEquals(ByteArray(32) { 0x80.toByte() }, raw.copyOfRange(32, 64))
    }

    @Test
    fun `high S is replaced by n minus S`() {
        val r = byteArrayOf(1)
        val sHigh = EcdsaSignatures.P256_ORDER.subtract(BigInteger.TEN)
        val sBytes = sHigh.toByteArray() // includes 0x00 sign byte
        val raw = EcdsaSignatures.derToRaw(derOf(r, sBytes))
        assertEquals(BigInteger.TEN, BigInteger(1, raw.copyOfRange(32, 64)))
    }

    @Test
    fun `malformed DER is rejected`() {
        val good = derOf(byteArrayOf(1), byteArrayOf(2))
        val cases = listOf(
            byteArrayOf(),
            byteArrayOf(0x31) + good.copyOfRange(1, good.size), // not a SEQUENCE
            good + byteArrayOf(0), // trailing byte
            good.copyOf(good.size - 1), // truncated
            derOf(byteArrayOf(0x80.toByte()), byteArrayOf(2)), // negative integer
            derOf(byteArrayOf(0, 1), byteArrayOf(2)), // non-minimal integer
            derOf(byteArrayOf(0), byteArrayOf(2)), // zero
            derOf(ByteArray(33) { 1 }, byteArrayOf(2)), // wider than 32 bytes
        )
        for ((i, c) in cases.withIndex()) {
            assertThrows("case $i", EcdsaSignatures.InvalidSignatureException::class.java) { EcdsaSignatures.derToRaw(c) }
        }
    }
}
