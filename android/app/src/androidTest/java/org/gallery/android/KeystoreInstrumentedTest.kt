package org.gallery.android

import androidx.test.ext.junit.runners.AndroidJUnit4
import androidx.test.platform.app.InstrumentationRegistry
import org.gallery.android.core.crypto.Base64Url
import org.gallery.android.core.crypto.EcdsaSignatures
import org.gallery.android.core.dpop.DpopProofBuilder
import org.gallery.android.security.KeyProtection
import org.gallery.android.security.KeystoreDeviceKey
import org.gallery.android.security.PairingState
import org.gallery.android.security.SecureStore
import org.junit.After
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNotEquals
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test
import org.junit.runner.RunWith
import java.math.BigInteger
import java.security.KeyFactory
import java.security.Signature
import java.security.spec.ECPoint
import java.security.spec.ECPublicKeySpec

/**
 * Device-only checks of the Android Keystore integration (not runnable on the JVM):
 * key generation with StrongBox fallback, DER → R||S proofs that verify against the
 * published JWK, and the AES-GCM pairing store.
 */
@RunWith(AndroidJUnit4::class)
class KeystoreInstrumentedTest {
    private val context = InstrumentationRegistry.getInstrumentation().targetContext
    private val alias = "test_device_key"

    @After
    fun cleanup() = KeystoreDeviceKey.delete(alias)

    @Test
    fun keystoreKeySignsVerifiableDpopProofs() {
        val key = KeystoreDeviceKey.create(context, alias)
        val protection = key.protection()
        assertNotEquals(KeyProtection.UNKNOWN, protection)

        val proof = DpopProofBuilder(key, { System.currentTimeMillis() / 1000 })
            .build("POST", "https://photos.example.org/api/v1/devices/token", "n", null)
        val parts = proof.split('.')
        val raw = Base64Url.decode(parts[2])!!
        assertEquals(64, raw.size)

        val jwk = key.publicJwk
        val certKey = java.security.KeyStore.getInstance("AndroidKeyStore").apply { load(null) }
            .getCertificate(alias).publicKey as java.security.interfaces.ECPublicKey
        val params = certKey.params
        val pub = KeyFactory.getInstance("EC").generatePublic(
            ECPublicKeySpec(ECPoint(BigInteger(1, Base64Url.decode(jwk.x)), BigInteger(1, Base64Url.decode(jwk.y))), params),
        )
        val ok = Signature.getInstance("SHA256withECDSA").run {
            initVerify(pub)
            update((parts[0] + "." + parts[1]).toByteArray(Charsets.US_ASCII))
            verify(EcdsaSignatures.rawToDer(raw))
        }
        assertTrue(ok)
    }

    @Test
    fun keyIsReloadedAndDeleted() {
        val created = KeystoreDeviceKey.create(context, alias)
        val loaded = KeystoreDeviceKey.load(alias)!!
        assertEquals(created.publicJwk, loaded.publicJwk)
        KeystoreDeviceKey.delete(alias)
        assertNull(KeystoreDeviceKey.load(alias))
    }

    @Test
    fun pairingStateRoundTripsEncrypted() {
        val store = SecureStore(context)
        val state = PairingState("https://photos.example.org", 3, alias, "anna", "Анна", listOf("upload", "sync"), 1)
        store.save(state)
        assertEquals(state, store.load())
        val onDisk = java.io.File(context.noBackupFilesDir, "pairing.bin").readBytes().toString(Charsets.ISO_8859_1)
        assertTrue("stored encrypted", !onDisk.contains("photos.example.org"))
        store.clear()
        assertNull(store.load())
    }
}
