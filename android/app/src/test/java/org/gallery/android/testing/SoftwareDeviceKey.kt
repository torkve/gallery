package org.gallery.android.testing

import org.gallery.android.core.crypto.DeviceKey
import org.gallery.android.core.crypto.EcPublicJwk
import java.math.BigInteger
import java.security.KeyFactory
import java.security.KeyPair
import java.security.KeyPairGenerator
import java.security.Signature
import java.security.interfaces.ECPublicKey
import java.security.spec.ECGenParameterSpec
import java.security.spec.ECParameterSpec
import java.security.spec.ECPoint
import java.security.spec.ECPublicKeySpec
import java.util.Base64

/** A JCA (SunEC) P-256 key standing in for the Android Keystore key. */
class SoftwareDeviceKey(val pair: KeyPair = generate()) : DeviceKey {
    override val publicJwk: EcPublicJwk = EcPublicJwk.fromPublicKey(pair.public as ECPublicKey)

    /** DER, exactly like Keystore's `SHA256withECDSA`. */
    override fun signDer(data: ByteArray): ByteArray = Signature.getInstance("SHA256withECDSA").run {
        initSign(pair.private)
        update(data)
        sign()
    }

    companion object {
        fun generate(): KeyPair = KeyPairGenerator.getInstance("EC").run {
            initialize(ECGenParameterSpec("secp256r1"))
            generateKeyPair()
        }

        val P256_PARAMS: ECParameterSpec by lazy { (generate().public as ECPublicKey).params }

        /** Public key from a JWK's x/y (what a verifier does). */
        fun publicKeyFromJwk(x: String, y: String): ECPublicKey {
            val dec = Base64.getUrlDecoder()
            val point = ECPoint(BigInteger(1, dec.decode(x)), BigInteger(1, dec.decode(y)))
            return KeyFactory.getInstance("EC").generatePublic(ECPublicKeySpec(point, P256_PARAMS)) as ECPublicKey
        }

        /** Independent ES256 verification of a JWS `R || S` signature (JDK P1363 format). */
        fun verifyRaw(key: ECPublicKey, data: ByteArray, rawSignature: ByteArray): Boolean =
            Signature.getInstance("SHA256withECDSAinP1363Format").run {
                initVerify(key)
                update(data)
                verify(rawSignature)
            }
    }
}
