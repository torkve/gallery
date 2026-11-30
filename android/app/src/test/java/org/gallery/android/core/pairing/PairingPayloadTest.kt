package org.gallery.android.core.pairing

import org.junit.Assert.assertEquals
import org.junit.Assert.assertThrows
import org.junit.Test

class PairingPayloadTest {
    @Test
    fun `parses the PROTOCOL example payload`() {
        val p = PairingPayload.parse(
            "gallery-pair:v1?server=https%3A%2F%2Fphotos.example.org&code=M3T7Q2KXW9ZB4RFD8YHN6CPA5E",
        )
        assertEquals("https://photos.example.org", p.server.value)
        assertEquals("M3T7Q2KXW9ZB4RFD8YHN6CPA5E", p.code)
        assertEquals("https://photos.example.org/api/v1/devices/pair", p.server.apiUrl("/devices/pair"))
    }

    @Test
    fun `manual code entry is normalised`() {
        assertEquals("M3T7Q2KXW9ZB4RFD8YHN6CPA5E", PairingPayload.normalizeCode("m3t7-q2kx w9zb-4rfd 8yhn-6cpa-5e"))
        assertThrows(PairingFormatException::class.java) { PairingPayload.normalizeCode("M3T7Q2KXW9ZB4RFD8YHN6CPA5") } // 25
        assertThrows(PairingFormatException::class.java) { PairingPayload.normalizeCode("M3T7Q2KXW9ZB4RFD8YHN6CPA5_") }
    }

    @Test
    fun `origin is normalised`() {
        assertEquals("https://photos.example.org", ServerOrigin.parse("HTTPS://Photos.Example.ORG:443/").value)
        assertEquals("https://photos.example.org:8443", ServerOrigin.parse("https://photos.example.org:8443").value)
    }

    @Test
    fun `rejects other schemes, versions and non-origin servers`() {
        val bad = listOf(
            "otherapp-pair:v1?server=https%3A%2F%2Fa.org&code=M3T7Q2KXW9ZB4RFD8YHN6CPA5E",
            "gallery-pair:v2?server=https%3A%2F%2Fa.org&code=M3T7Q2KXW9ZB4RFD8YHN6CPA5E",
            "gallery-pair:v1?server=http%3A%2F%2Fa.org&code=M3T7Q2KXW9ZB4RFD8YHN6CPA5E",
            "gallery-pair:v1?server=https%3A%2F%2Fa.org%2Fphotos&code=M3T7Q2KXW9ZB4RFD8YHN6CPA5E",
            "gallery-pair:v1?server=https%3A%2F%2Fuser%40a.org&code=M3T7Q2KXW9ZB4RFD8YHN6CPA5E",
            "gallery-pair:v1?server=https%3A%2F%2Fa.org",
            "gallery-pair:v1?code=M3T7Q2KXW9ZB4RFD8YHN6CPA5E",
            "gallery-pair:v1?server=https%3A%2F%2Fa.org&server=https%3A%2F%2Fb.org&code=M3T7Q2KXW9ZB4RFD8YHN6CPA5E",
            "https://a.org",
            "",
        )
        for (b in bad) assertThrows(b, PairingFormatException::class.java) { PairingPayload.parse(b) }
    }
}
