package org.gallery.android.core.crypto

import java.math.BigInteger

/**
 * Conversion between the ASN.1 DER ECDSA signature that JCA / Android Keystore
 * produce (`SEQUENCE { INTEGER r, INTEGER s }`) and the fixed-width JWS form
 * `R || S` that ES256 requires (PROTOCOL.md §2, RFC 7518 §3.4).
 */
object EcdsaSignatures {
    /** Width of one P-256 scalar in bytes. */
    const val P256_SCALAR_BYTES = 32

    /** Order n of the P-256 group. */
    val P256_ORDER: BigInteger =
        BigInteger("FFFFFFFF00000000FFFFFFFFFFFFFFFFBCE6FAADA7179E84F3B9CAC2FC632551", 16)
    private val P256_HALF_ORDER: BigInteger = P256_ORDER.shiftRight(1)

    class InvalidSignatureException(message: String) : IllegalArgumentException(message)

    /**
     * DER → `R || S` with each half left-padded to [width] bytes. Rejects anything that is
     * not a strict DER encoding of two positive integers that fit [width] bytes. When
     * [normalizeLowS] is set, S is replaced by n − S if it is in the upper half of the
     * group order (both are valid signatures; low-S is the form strict verifiers accept).
     */
    fun derToRaw(der: ByteArray, width: Int = P256_SCALAR_BYTES, normalizeLowS: Boolean = true): ByteArray {
        var pos = 0
        fun byteAt(i: Int): Int {
            if (i >= der.size) throw InvalidSignatureException("truncated DER signature")
            return der[i].toInt() and 0xff
        }
        fun readLength(): Int {
            val first = byteAt(pos++)
            if (first < 0x80) return first
            if (first != 0x81) throw InvalidSignatureException("unsupported DER length form")
            val len = byteAt(pos++)
            if (len < 0x80) throw InvalidSignatureException("non-minimal DER length")
            return len
        }
        fun readInteger(): BigInteger {
            if (byteAt(pos++) != 0x02) throw InvalidSignatureException("expected DER INTEGER")
            val len = readLength()
            if (len == 0 || pos + len > der.size) throw InvalidSignatureException("bad INTEGER length")
            val bytes = der.copyOfRange(pos, pos + len)
            pos += len
            if (bytes[0].toInt() and 0x80 != 0) throw InvalidSignatureException("negative INTEGER")
            if (len > 1 && bytes[0].toInt() == 0 && bytes[1].toInt() and 0x80 == 0) {
                throw InvalidSignatureException("non-minimal INTEGER")
            }
            val value = BigInteger(1, bytes)
            if (value.signum() == 0) throw InvalidSignatureException("zero INTEGER")
            return value
        }

        if (byteAt(pos++) != 0x30) throw InvalidSignatureException("expected DER SEQUENCE")
        val seqLen = readLength()
        if (pos + seqLen != der.size) throw InvalidSignatureException("SEQUENCE length mismatch")
        val r = readInteger()
        var s = readInteger()
        if (pos != der.size) throw InvalidSignatureException("trailing bytes after signature")
        if (normalizeLowS && width == P256_SCALAR_BYTES && s > P256_HALF_ORDER) {
            s = P256_ORDER.subtract(s)
        }
        val out = ByteArray(2 * width)
        writeFixed(r, out, 0, width)
        writeFixed(s, out, width, width)
        return out
    }

    /** `R || S` → strict DER (used by tests and for verifying with plain JCA). */
    fun rawToDer(raw: ByteArray): ByteArray {
        if (raw.isEmpty() || raw.size % 2 != 0) throw InvalidSignatureException("raw signature must have even length")
        val width = raw.size / 2
        val r = encodeInteger(BigInteger(1, raw.copyOfRange(0, width)))
        val s = encodeInteger(BigInteger(1, raw.copyOfRange(width, raw.size)))
        val body = r + s
        return byteArrayOf(0x30) + encodeLength(body.size) + body
    }

    private fun writeFixed(value: BigInteger, out: ByteArray, offset: Int, width: Int) {
        val mag = value.toByteArray().let { if (it.size > 1 && it[0].toInt() == 0) it.copyOfRange(1, it.size) else it }
        if (mag.size > width) throw InvalidSignatureException("integer wider than $width bytes")
        System.arraycopy(mag, 0, out, offset + width - mag.size, mag.size)
    }

    private fun encodeInteger(value: BigInteger): ByteArray {
        val bytes = value.toByteArray() // minimal two's complement, positive => leading 0 if needed
        return byteArrayOf(0x02) + encodeLength(bytes.size) + bytes
    }

    private fun encodeLength(len: Int): ByteArray = when {
        len < 0x80 -> byteArrayOf(len.toByte())
        len <= 0xff -> byteArrayOf(0x81.toByte(), len.toByte())
        else -> throw InvalidSignatureException("DER length too large")
    }
}
