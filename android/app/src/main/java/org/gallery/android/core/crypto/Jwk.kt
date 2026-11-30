package org.gallery.android.core.crypto

import kotlinx.serialization.Serializable
import java.math.BigInteger
import java.security.MessageDigest
import java.security.interfaces.ECPublicKey

/**
 * A P-256 public key as the exact JWK of PROTOCOL.md §1:
 * `{"kty":"EC","crv":"P-256","x":…,"y":…}` with 32-byte big-endian coordinates.
 */
@Serializable
data class EcPublicJwk(
    val kty: String = "EC",
    val crv: String = "P-256",
    val x: String,
    val y: String,
) {
    /** RFC 7638 thumbprint input: members in lexicographic order, no whitespace. */
    fun canonicalJson(): String = """{"crv":"$crv","kty":"$kty","x":"$x","y":"$y"}"""

    /** `jkt`: base64url(SHA-256(canonical JSON)). */
    fun thumbprint(): String =
        Base64Url.encode(MessageDigest.getInstance("SHA-256").digest(canonicalJson().toByteArray(Charsets.UTF_8)))

    companion object {
        fun fromPublicKey(key: ECPublicKey): EcPublicJwk {
            require(key.params.curve.field.fieldSize == 256) { "device key must be P-256" }
            return EcPublicJwk(
                x = Base64Url.encode(fixed32(key.w.affineX)),
                y = Base64Url.encode(fixed32(key.w.affineY)),
            )
        }

        /** Unsigned big-endian, left-padded with zeros to 32 bytes. */
        fun fixed32(value: BigInteger): ByteArray {
            val mag = value.toByteArray().let { if (it.size > 1 && it[0].toInt() == 0) it.copyOfRange(1, it.size) else it }
            require(value.signum() >= 0 && mag.size <= 32) { "coordinate out of range" }
            return ByteArray(32 - mag.size) + mag
        }
    }
}
