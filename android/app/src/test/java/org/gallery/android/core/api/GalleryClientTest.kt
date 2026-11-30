package org.gallery.android.core.api

import kotlinx.serialization.json.jsonPrimitive
import okhttp3.mockwebserver.MockResponse
import okhttp3.mockwebserver.MockWebServer
import org.gallery.android.core.pairing.ServerOrigin
import org.gallery.android.testing.FakeGalleryServer
import org.gallery.android.testing.SoftwareDeviceKey
import org.junit.After
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNotEquals
import org.junit.Assert.assertNull
import org.junit.Assert.assertThrows
import org.junit.Assert.assertTrue
import org.junit.Before
import org.junit.Test

class GalleryClientTest {
    private lateinit var fake: FakeGalleryServer
    private val key = SoftwareDeviceKey()
    private var nowMillis = System.currentTimeMillis()

    @Before
    fun setUp() {
        fake = FakeGalleryServer().start()
    }

    @After
    fun tearDown() = fake.stop()

    /** Token requests that passed proof verification (excludes nonce-less first attempts). */
    private fun tokenIssues() = fake.proofs.count { it["htu"]!!.jsonPrimitive.content.endsWith("/devices/token") }

    private fun client(k: SoftwareDeviceKey = key, clock: () -> Long = { nowMillis }) =
        GalleryClient(ServerOrigin.parse(fake.origin, allowHttp = true), k, GalleryClient.defaultHttpClient(), clock)

    @Test
    fun `pairing does the nonce dance and the failed attempt does not consume the code`() {
        val c = client()
        val resp = c.pair("M3T7Q2KXW9ZB4RFD8YHN6CPA5E", "Pixel")
        assertEquals(3, resp.deviceId)
        assertEquals("anna", resp.user.username)
        assertEquals(listOf("upload", "sync"), resp.token.scopes)
        assertEquals(1, fake.nonceRejections) // first attempt had no nonce
        assertEquals(listOf("POST /api/v1/devices/pair", "POST /api/v1/devices/pair"), fake.requests)
        assertEquals(key.publicJwk, fake.pairedJwk)
        assertTrue(fake.proofFailures.isEmpty())
        // The pairing token is used directly: no /devices/token call needed.
        c.syncState()
        assertEquals(listOf("POST /api/v1/devices/pair", "POST /api/v1/devices/pair", "GET /api/v1/sync/state"), fake.requests)
    }

    @Test
    fun `pairing errors are mapped to codes`() {
        val e = assertThrows(ApiException::class.java) { client().pair("AAAAAAAAAAAAAAAAAAAAAAAAAA", "x") }
        assertEquals(ErrorCodes.PAIRING_CODE_INVALID, e.code)
        assertEquals(401, e.status)

        fake.pairingCode = "M3T7Q2KXW9ZB4RFD8YHN6CPA5E"
        fake.registerDevice(key.publicJwk)
        val e2 = assertThrows(ApiException::class.java) { client().pair("M3T7Q2KXW9ZB4RFD8YHN6CPA5E", "x") }
        assertEquals(ErrorCodes.ALREADY_EXISTS, e2.code)
    }

    @Test
    fun `token is cached, refreshed before expiry and after invalid_token`() {
        fake.registerDevice(key.publicJwk)
        val c = client()
        c.syncState()
        c.syncState()
        assertEquals(1, tokenIssues())

        // Fewer than 60 s left → refresh first.
        nowMillis += (600 - 59) * 1000L
        fake.nowSeconds = { nowMillis / 1000 }
        c.syncState()
        assertEquals(2, tokenIssues())

        // Server forgot the token → 401 invalid_token → refresh → retry once.
        fake.expireAllTokens()
        c.syncState()
        assertEquals(3, tokenIssues())
        assertTrue(fake.proofFailures.isEmpty())
    }

    @Test
    fun `proof claims bind method, url and token`() {
        fake.registerDevice(key.publicJwk)
        val c = client()
        c.checkUploads(listOf(UploadCheckItem("e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855", 0)))
        val last = fake.proofs.last()
        assertEquals("POST", last["htm"]!!.jsonPrimitive.content)
        assertEquals(fake.origin + "/api/v1/uploads/check", last["htu"]!!.jsonPrimitive.content)
        assertTrue(last.containsKey("ath"))
        val tokenProof = fake.proofs.first { it["htu"]!!.jsonPrimitive.content.endsWith("/devices/token") }
        assertNull(tokenProof["ath"])
        val jtis = fake.proofs.map { it["jti"]!!.jsonPrimitive.content }
        assertEquals(jtis.size, jtis.toSet().size)
    }

    @Test
    fun `nonce rotation is handled with one retry`() {
        fake.registerDevice(key.publicJwk)
        val c = client()
        c.syncState()
        val before = c.currentNonce
        fake.rotateNonce()
        c.syncState()
        assertNotEquals(before, c.currentNonce)
        assertEquals(2, fake.nonceRejections) // initial + after rotation
    }

    @Test
    fun `revoked device raises DeviceRevokedException`() {
        fake.registerDevice(key.publicJwk)
        fake.revoked += key.publicJwk.thumbprint()
        assertThrows(DeviceRevokedException::class.java) { client().syncState() }
    }

    @Test
    fun `unpair revokes the device on the server`() {
        fake.registerDevice(key.publicJwk)
        val c = client()
        c.revokeSelf()
        assertTrue(fake.requests.contains("DELETE /api/v1/devices/self"))
        assertTrue(key.publicJwk.thumbprint() in fake.revoked)
        // Afterwards the device is gone: a new token is refused.
        assertThrows(DeviceRevokedException::class.java) { c.syncState() }
        // Unpairing again (e.g. a retry) sees the device as already revoked.
        assertThrows(DeviceRevokedException::class.java) { client().revokeSelf() }
    }

    @Test
    fun `unpair against a busy server reports the error`() {
        fake.registerDevice(key.publicJwk)
        fake.failNext["DELETE /devices/self"] = 503 to "service_unavailable"
        val e = assertThrows(ApiException::class.java) { client().revokeSelf() }
        assertEquals(503, e.status)
        assertTrue(key.publicJwk.thumbprint() !in fake.revoked)
    }

    @Test
    fun `phone clock far off is corrected from the server Date header`() {
        fake.registerDevice(key.publicJwk)
        val serverNow = System.currentTimeMillis() / 1000
        fake.nowSeconds = { serverNow }
        nowMillis = (serverNow - 3600) * 1000 // phone one hour behind
        val c = client()
        c.syncState() // nonce → invalid_dpop_proof (iat) → skew corrected → success
        assertTrue(fake.proofFailures.all { it == "iat skew" })
        assertTrue(fake.proofFailures.isNotEmpty())
    }

    @Test
    fun `bodiless HEAD errors map by status and 429 exposes Retry-After`() {
        val raw = MockWebServer()
        raw.enqueue(MockResponse().setResponseCode(401))
        raw.enqueue(MockResponse().setResponseCode(410))
        raw.enqueue(MockResponse().setResponseCode(429).setHeader("Retry-After", "17")
            .setBody("""{"error":{"code":"rate_limited","message":"slow down"}}"""))
        raw.start()
        try {
            val c = GalleryClient(ServerOrigin.parse(raw.url("/").toString(), allowHttp = true), key, GalleryClient.defaultHttpClient())
            assertEquals(ErrorCodes.UPLOAD_TOKEN_INVALID, assertThrows(ApiException::class.java) { c.uploadOffset(1, "t") }.code)
            assertEquals(ErrorCodes.UPLOAD_EXPIRED, assertThrows(ApiException::class.java) { c.uploadOffset(1, "t") }.code)
            val e = assertThrows(ApiException::class.java) { c.finishUpload(1, "t") }
            assertEquals(ErrorCodes.RATE_LIMITED, e.code)
            assertEquals(17L, e.retryAfterSeconds)
        } finally {
            raw.shutdown()
        }
    }
}
