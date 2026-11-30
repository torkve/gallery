package org.gallery.android.security

import android.content.Context
import android.content.pm.PackageManager
import android.os.Build
import android.security.keystore.KeyGenParameterSpec
import android.security.keystore.KeyInfo
import android.security.keystore.KeyProperties
import android.security.keystore.StrongBoxUnavailableException
import android.util.Log
import org.gallery.android.core.crypto.DeviceKey
import org.gallery.android.core.crypto.EcPublicJwk
import java.security.KeyFactory
import java.security.KeyPairGenerator
import java.security.KeyStore
import java.security.PrivateKey
import java.security.ProviderException
import java.security.Signature
import java.security.interfaces.ECPublicKey
import java.security.spec.ECGenParameterSpec

/** Where the private key lives, as reported by Keystore. */
enum class KeyProtection { STRONGBOX, TRUSTED_ENVIRONMENT, SOFTWARE, UNKNOWN }

/**
 * The device key in Android Keystore (PROTOCOL.md §1): P-256, `PURPOSE_SIGN`, SHA-256,
 * StrongBox-backed when `FEATURE_STRONGBOX_KEYSTORE` is present, never exportable.
 * Not bound to user authentication: background uploads must sign while the phone is
 * locked.
 */
class KeystoreDeviceKey private constructor(private val alias: String) : DeviceKey {
    private val keyStore: KeyStore = KeyStore.getInstance(ANDROID_KEYSTORE).apply { load(null) }

    private val privateKey: PrivateKey
        get() = keyStore.getKey(alias, null) as? PrivateKey
            ?: throw IllegalStateException("device key '$alias' is missing")

    override val publicJwk: EcPublicJwk by lazy {
        val cert = keyStore.getCertificate(alias) ?: throw IllegalStateException("device key '$alias' has no certificate")
        EcPublicJwk.fromPublicKey(cert.publicKey as ECPublicKey)
    }

    override fun signDer(data: ByteArray): ByteArray =
        Signature.getInstance("SHA256withECDSA").run {
            initSign(privateKey)
            update(data)
            sign()
        }

    fun protection(): KeyProtection = try {
        val factory = KeyFactory.getInstance(privateKey.algorithm, ANDROID_KEYSTORE)
        val info = factory.getKeySpec(privateKey, KeyInfo::class.java)
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) {
            when (info.securityLevel) {
                KeyProperties.SECURITY_LEVEL_STRONGBOX -> KeyProtection.STRONGBOX
                KeyProperties.SECURITY_LEVEL_TRUSTED_ENVIRONMENT -> KeyProtection.TRUSTED_ENVIRONMENT
                KeyProperties.SECURITY_LEVEL_SOFTWARE -> KeyProtection.SOFTWARE
                else -> KeyProtection.UNKNOWN
            }
        } else {
            @Suppress("DEPRECATION")
            if (info.isInsideSecureHardware) KeyProtection.TRUSTED_ENVIRONMENT else KeyProtection.SOFTWARE
        }
    } catch (e: Exception) {
        Log.w(TAG, "cannot read key info", e)
        KeyProtection.UNKNOWN
    }

    companion object {
        private const val TAG = "KeystoreDeviceKey"
        private const val ANDROID_KEYSTORE = "AndroidKeyStore"
        const val DEFAULT_ALIAS = "gallery_device_key"

        /** The existing key, or null if none was created (or it was lost). */
        fun load(alias: String = DEFAULT_ALIAS): KeystoreDeviceKey? {
            val ks = KeyStore.getInstance(ANDROID_KEYSTORE).apply { load(null) }
            return if (ks.containsAlias(alias)) KeystoreDeviceKey(alias) else null
        }

        /** Deletes any key under [alias] and creates a new one. */
        fun create(context: Context, alias: String = DEFAULT_ALIAS): KeystoreDeviceKey {
            delete(alias)
            val strongBox = Build.VERSION.SDK_INT >= Build.VERSION_CODES.P &&
                context.packageManager.hasSystemFeature(PackageManager.FEATURE_STRONGBOX_KEYSTORE)
            if (strongBox) {
                try {
                    generate(alias, strongBox = true)
                    return KeystoreDeviceKey(alias)
                } catch (e: StrongBoxUnavailableException) {
                    Log.w(TAG, "StrongBox unavailable, falling back to TEE", e)
                } catch (e: ProviderException) {
                    // Some StrongBox implementations fail generation with a ProviderException.
                    Log.w(TAG, "StrongBox key generation failed, falling back to TEE", e)
                }
                delete(alias)
            }
            generate(alias, strongBox = false)
            return KeystoreDeviceKey(alias)
        }

        fun delete(alias: String = DEFAULT_ALIAS) {
            val ks = KeyStore.getInstance(ANDROID_KEYSTORE).apply { load(null) }
            if (ks.containsAlias(alias)) ks.deleteEntry(alias)
        }

        private fun generate(alias: String, strongBox: Boolean) {
            val spec = KeyGenParameterSpec.Builder(alias, KeyProperties.PURPOSE_SIGN)
                .setAlgorithmParameterSpec(ECGenParameterSpec("secp256r1"))
                .setDigests(KeyProperties.DIGEST_SHA256)
                .apply { if (strongBox && Build.VERSION.SDK_INT >= Build.VERSION_CODES.P) setIsStrongBoxBacked(true) }
                .build()
            KeyPairGenerator.getInstance(KeyProperties.KEY_ALGORITHM_EC, ANDROID_KEYSTORE).run {
                initialize(spec)
                generateKeyPair()
            }
        }
    }
}
