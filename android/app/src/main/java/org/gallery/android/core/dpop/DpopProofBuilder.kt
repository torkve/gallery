package org.gallery.android.core.dpop

import kotlinx.serialization.json.buildJsonObject
import kotlinx.serialization.json.put
import org.gallery.android.core.crypto.Base64Url
import org.gallery.android.core.crypto.DeviceKey
import org.gallery.android.core.crypto.EcdsaSignatures
import org.gallery.android.core.crypto.Hashing
import java.io.IOException
import java.security.GeneralSecurityException
import java.security.ProviderException
import java.security.SecureRandom

/** The device key could not sign (Keystore failure). */
class SigningException(cause: Throwable) : IOException("device key signing failed: ${cause.message}", cause)

/**
 * Builds DPoP proofs exactly as PROTOCOL.md §2 profiles RFC 9449:
 *
 * header `{"typ":"dpop+jwt","alg":"ES256","jwk":{kty,crv,x,y}}`, payload
 * `{jti, htm, htu, iat, nonce?, ath?}`, ES256 signature as 64-byte `R || S`
 * (converted from the DER the key produces).
 */
class DpopProofBuilder(
    private val key: DeviceKey,
    /** Current time in Unix seconds (may include a server clock-skew correction). */
    private val nowSeconds: () -> Long,
    private val random: SecureRandom = SecureRandom(),
) {
    private val headerB64: String by lazy {
        val jwk = key.publicJwk
        val header = buildJsonObject {
            put("typ", "dpop+jwt")
            put("alg", "ES256")
            put("jwk", buildJsonObject {
                put("kty", jwk.kty)
                put("crv", jwk.crv)
                put("x", jwk.x)
                put("y", jwk.y)
            })
        }
        Base64Url.encode(header.toString().toByteArray(Charsets.UTF_8))
    }

    /**
     * A fresh proof for one request.
     *
     * @param method HTTP method; upper-cased into `htm`.
     * @param htu origin + path as sent on the wire, without query or fragment ([htu]).
     * @param nonce the latest `DPoP-Nonce` seen, or null on the very first request.
     * @param accessToken the token in `Authorization: DPoP …`, if the request carries one.
     */
    fun build(method: String, htu: String, nonce: String?, accessToken: String?): String {
        require(!htu.contains('?') && !htu.contains('#')) { "htu must not carry a query or fragment" }
        val jtiBytes = ByteArray(JTI_BYTES).also(random::nextBytes)
        val payload = buildJsonObject {
            put("jti", Base64Url.encode(jtiBytes))
            put("htm", method.uppercase())
            put("htu", htu)
            put("iat", nowSeconds())
            if (nonce != null) put("nonce", nonce)
            if (accessToken != null) put("ath", ath(accessToken))
        }
        val signingInput = headerB64 + "." + Base64Url.encode(payload.toString().toByteArray(Charsets.UTF_8))
        val der = try {
            key.signDer(signingInput.toByteArray(Charsets.US_ASCII))
        } catch (e: GeneralSecurityException) {
            throw SigningException(e)
        } catch (e: ProviderException) {
            throw SigningException(e) // Keystore/StrongBox failures surface as ProviderException
        } catch (e: IllegalStateException) {
            throw SigningException(e) // key deleted meanwhile (unpair)
        }
        val raw = try {
            EcdsaSignatures.derToRaw(der)
        } catch (e: EcdsaSignatures.InvalidSignatureException) {
            throw SigningException(e)
        }
        return signingInput + "." + Base64Url.encode(raw)
    }

    companion object {
        /** 16 random bytes → 22 base64url characters (≥ 16 bytes, ≤ 64 chars required). */
        const val JTI_BYTES = 16

        /** `ath` = base64url(SHA-256(ASCII(access_token))). */
        fun ath(accessToken: String): String =
            Base64Url.encode(Hashing.sha256(accessToken.toByteArray(Charsets.US_ASCII)))

        /** `htu` for [origin] (no trailing slash) and the raw, percent-encoded request path. */
        fun htu(origin: String, encodedPath: String): String {
            val path = encodedPath.substringBefore('?').substringBefore('#')
            return origin.trimEnd('/') + path
        }
    }
}
