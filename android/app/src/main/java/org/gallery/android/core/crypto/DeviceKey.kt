package org.gallery.android.core.crypto

/**
 * The installation's long-term P-256 key (PROTOCOL.md §1). Implementations keep the
 * private key wherever they like (Android Keystore in the app, a software key in tests).
 */
interface DeviceKey {
    /** The public key as the protocol's JWK. */
    val publicJwk: EcPublicJwk

    /**
     * ECDSA P-256 / SHA-256 over [data] in ASN.1 DER form, exactly as
     * `Signature.getInstance("SHA256withECDSA")` returns it. The DPoP builder converts it.
     */
    fun signDer(data: ByteArray): ByteArray
}
