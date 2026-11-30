package org.gallery.android.core.dpop

import kotlinx.serialization.json.Json
import kotlinx.serialization.json.JsonObject
import kotlinx.serialization.json.jsonObject
import kotlinx.serialization.json.jsonPrimitive
import kotlinx.serialization.json.long
import org.gallery.android.core.crypto.Base64Url
import org.gallery.android.core.crypto.EcPublicJwk
import org.gallery.android.testing.SoftwareDeviceKey
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertThrows
import org.junit.Assert.assertTrue
import org.junit.Test
import java.math.BigInteger
import java.security.SecureRandom
import java.security.interfaces.ECPublicKey

class DpopProofBuilderTest {
    private val key = SoftwareDeviceKey()
    private val iat = 1715938230L // PROTOCOL.md §3.2 example
    private val builder = DpopProofBuilder(key, { iat })

    private fun decode(part: String): JsonObject {
        assertFalse("no padding", part.contains('='))
        return Json.parseToJsonElement(Base64Url.decode(part)!!.toString(Charsets.UTF_8)).jsonObject
    }

    @Test
    fun `pairing proof matches the PROTOCOL example shape and verifies`() {
        val proof = builder.build("post", "https://photos.example.org/api/v1/devices/pair", "n_3qT9xW1yZ", null)
        val parts = proof.split('.')
        assertEquals(3, parts.size)

        val header = decode(parts[0])
        assertEquals(listOf("typ", "alg", "jwk"), header.keys.toList())
        assertEquals("dpop+jwt", header["typ"]!!.jsonPrimitive.content)
        assertEquals("ES256", header["alg"]!!.jsonPrimitive.content)
        val jwk = header["jwk"]!!.jsonObject
        assertEquals(setOf("kty", "crv", "x", "y"), jwk.keys) // exactly these, no "d"
        assertEquals("EC", jwk["kty"]!!.jsonPrimitive.content)
        assertEquals("P-256", jwk["crv"]!!.jsonPrimitive.content)
        assertEquals(key.publicJwk.x, jwk["x"]!!.jsonPrimitive.content)
        assertEquals(key.publicJwk.y, jwk["y"]!!.jsonPrimitive.content)

        val payload = decode(parts[1])
        assertEquals(setOf("jti", "htm", "htu", "iat", "nonce"), payload.keys) // no ath without a token
        assertEquals("POST", payload["htm"]!!.jsonPrimitive.content)
        assertEquals("https://photos.example.org/api/v1/devices/pair", payload["htu"]!!.jsonPrimitive.content)
        assertEquals(iat, payload["iat"]!!.jsonPrimitive.long)
        assertTrue("iat is a JSON integer", payload["iat"]!!.jsonPrimitive.isString.not())
        assertEquals("n_3qT9xW1yZ", payload["nonce"]!!.jsonPrimitive.content)
        val jti = payload["jti"]!!.jsonPrimitive.content
        assertTrue(jti.length <= 64)
        assertTrue(Base64Url.decode(jti)!!.size >= 16)

        val sig = Base64Url.decode(parts[2])!!
        assertEquals(64, sig.size)
        val pub = SoftwareDeviceKey.publicKeyFromJwk(jwk["x"]!!.jsonPrimitive.content, jwk["y"]!!.jsonPrimitive.content)
        assertTrue(SoftwareDeviceKey.verifyRaw(pub, (parts[0] + "." + parts[1]).toByteArray(Charsets.US_ASCII), sig))
        // A tampered payload must not verify.
        val tampered = Base64Url.encode(payload.toString().replace("POST", "GET").toByteArray())
        assertFalse(SoftwareDeviceKey.verifyRaw(pub, (parts[0] + "." + tampered).toByteArray(), sig))
    }

    @Test
    fun `api proof carries ath of the access token`() {
        // RFC 9449 §7.1 example token and its ath.
        val proof = builder.build("GET", "https://photos.example.org/api/v1/sync/state", "n1", "Kz~8mXK1EalYznwH-LC-1fBAo.4Ljp~zsPE_NeO.gxU")
        val payload = decode(proof.split('.')[1])
        assertEquals("fUHyO2r2Z3DZ53EsNrWBb0xWXoaNy59IiKCAqksmQEo", payload["ath"]!!.jsonPrimitive.content)
        // PROTOCOL.md example token (value computed independently with Python hashlib).
        assertEquals("uRMdfQCjp9xP1Kv6lGW2wdkXZuP-aWOpoBBZm4d8xH8", DpopProofBuilder.ath("gat_Zq0yX2m4K8uQ1vW7sR3tB6nP9cL5dF0hJ"))
    }

    @Test
    fun `first request without a nonce omits the claim`() {
        val payload = decode(builder.build("POST", "https://h/api/v1/devices/token", null, null).split('.')[1])
        assertNull(payload["nonce"])
    }

    @Test
    fun `jti is never reused`() {
        val seen = HashSet<String>()
        repeat(2000) {
            val p = decode(builder.build("POST", "https://h/api/v1/x", "n", null).split('.')[1])
            assertTrue(seen.add(p["jti"]!!.jsonPrimitive.content))
        }
    }

    @Test
    fun `htu keeps the encoded path and drops query and fragment`() {
        assertEquals("https://photos.example.org/api/v1/uploads/901",
            DpopProofBuilder.htu("https://photos.example.org/", "/api/v1/uploads/901?x=1#f"))
        assertEquals("https://h/api/v1/tags/a%2Fb", DpopProofBuilder.htu("https://h", "/api/v1/tags/a%2Fb"))
        assertThrows(IllegalArgumentException::class.java) { builder.build("GET", "https://h/a?b", "n", null) }
    }

    @Test
    fun `thumbprint of the PROTOCOL example key equals the RFC 9449 value`() {
        val jwk = EcPublicJwk(x = "l8tFrhx-34tV3hRICRDY9zCkDlpBhF42UQUfWVAWBFs", y = "9VE4jf_Ok_o64zbTTlcuNJajHmt6v9TDVrU0CdvGRDA")
        assertEquals("""{"crv":"P-256","kty":"EC","x":"l8tFrhx-34tV3hRICRDY9zCkDlpBhF42UQUfWVAWBFs","y":"9VE4jf_Ok_o64zbTTlcuNJajHmt6v9TDVrU0CdvGRDA"}""",
            jwk.canonicalJson())
        assertEquals("0ZcOCORZNYy-DWpqq30jZyJGHTN0d2HglBV3uiguA4I", jwk.thumbprint())
        // The example point is on P-256 (key construction validates it).
        SoftwareDeviceKey.publicKeyFromJwk(jwk.x, jwk.y)
    }

    @Test
    fun `jwk coordinates are left-padded to 32 bytes`() {
        assertEquals(32, EcPublicJwk.fixed32(BigInteger.ONE).size)
        assertEquals(1, EcPublicJwk.fixed32(BigInteger.ONE)[31].toInt())
        // Find a real key with a short X coordinate and check the round trip.
        val rnd = SecureRandom()
        var found = false
        repeat(4000) {
            if (found) return@repeat
            val k = SoftwareDeviceKey()
            val pub = k.pair.public as ECPublicKey
            if (pub.w.affineX.bitLength() <= 248) {
                val x = Base64Url.decode(k.publicJwk.x)!!
                assertEquals(32, x.size)
                assertEquals(0, x[0].toInt())
                assertEquals(pub.w.affineX, BigInteger(1, x))
                found = true
            }
            rnd.nextInt()
        }
        assertTrue("a key with a leading-zero X coordinate was generated", found)
    }
}
