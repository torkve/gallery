package org.gallery.android.core.api

import kotlinx.serialization.KSerializer
import kotlinx.serialization.SerializationException
import kotlinx.serialization.json.JsonObject
import kotlinx.serialization.json.jsonObject
import kotlinx.serialization.json.jsonPrimitive
import kotlinx.serialization.json.longOrNull
import okhttp3.MediaType
import okhttp3.MediaType.Companion.toMediaType
import okhttp3.OkHttpClient
import okhttp3.Request
import okhttp3.RequestBody
import okhttp3.RequestBody.Companion.toRequestBody
import okhttp3.Response
import okio.BufferedSink
import org.gallery.android.core.crypto.DeviceKey
import org.gallery.android.core.dpop.DpopProofBuilder
import org.gallery.android.core.pairing.ServerOrigin
import java.io.IOException
import java.io.OutputStream
import java.security.SecureRandom
import java.util.concurrent.TimeUnit
import kotlin.math.abs

/** Bytes of one `PATCH` body. [writeTo] may be called more than once (re-reads the source). */
interface ChunkSource {
    val length: Long
    fun writeTo(out: OutputStream)
}

/** The server routes the phone uses; [GalleryClient] is the HTTP implementation. */
interface GalleryApi {
    fun checkUploads(items: List<UploadCheckItem>): List<UploadCheckResult>
    fun createUpload(request: CreateUploadRequest): CreateUploadResult
    /** `HEAD /uploads/{id}` → `Upload-Offset`. */
    fun uploadOffset(id: Long, uploadToken: String): Long
    /** `PATCH /uploads/{id}` → the new `Upload-Offset`. */
    fun appendUpload(id: Long, uploadToken: String, offset: Long, chunk: ChunkSource): Long
    fun finishUpload(id: Long, uploadToken: String): FinishUploadResponse
    /** `DELETE /uploads/{id}`: discards an unfinished upload and its staged bytes. */
    fun discardUpload(id: Long, uploadToken: String)
    fun syncState(): SyncStateResponse
    fun syncAssets(request: SyncAssetsRequest): SyncAssetsResponse
    /** `DELETE /devices/self` (PROTOCOL.md §4.1): the device revokes itself. */
    fun revokeSelf()
}

/**
 * HTTP client for one paired server.
 *
 * - Every device-authenticated request carries a fresh DPoP proof (new `jti`, latest
 *   nonce, `ath` when an access token is sent) — PROTOCOL.md §2, §5.
 * - `401 use_dpop_nonce` is retried once with the nonce from the response; the latest
 *   `DPoP-Nonce` of any response is kept for the next proof (§2.2).
 * - Access tokens are cached and refreshed when fewer than 60 s remain or after
 *   `401 invalid_token` (§4); `401 device_revoked` raises [DeviceRevokedException].
 * - Upload-token routes (`HEAD`/`PATCH`/`finish`/`DELETE`) carry only `Upload-Token` (§6.2).
 */
class GalleryClient(
    val origin: ServerOrigin,
    private val key: DeviceKey,
    baseHttp: OkHttpClient,
    private val clockMillis: () -> Long = System::currentTimeMillis,
    random: SecureRandom = SecureRandom(),
) : GalleryApi {
    // OkHttp's transparent retry would resend the same DPoP proof (same jti), which the
    // server rejects as a replay; retries are done here with a fresh proof instead.
    private val http: OkHttpClient = baseHttp.newBuilder().retryOnConnectionFailure(false).build()
    private val finishHttp: OkHttpClient = http.newBuilder().readTimeout(FINISH_TIMEOUT_SECONDS, TimeUnit.SECONDS).build()
    // Unpair must not hang on an unreachable server: the user is waiting for it.
    private val shortHttp: OkHttpClient = http.newBuilder().callTimeout(SHORT_CALL_TIMEOUT_SECONDS, TimeUnit.SECONDS).build()

    @Volatile private var nonce: String? = null
    @Volatile private var skewSeconds: Long = 0
    private val tokenLock = Any()
    private var token: CachedToken? = null

    private val proofs = DpopProofBuilder(key, { clockMillis() / 1000 + skewSeconds }, random)

    private data class CachedToken(val value: String, val expiresAtMillis: Long, val scopes: List<String>)

    /** The last nonce seen (exposed for diagnostics/tests). */
    val currentNonce: String? get() = nonce

    // ---- pairing and tokens -------------------------------------------------------

    /** `POST /devices/pair` (§3.2). Not retried on transport errors: the code is single-use. */
    fun pair(code: String, deviceName: String): PairDeviceResponse {
        val body = WireJson.encodeToString(
            PairDeviceRequest.serializer(),
            PairDeviceRequest(code = code, name = deviceName, publicKeyJwk = key.publicJwk),
        )
        val resp = dpopJson("POST", "/devices/pair", body, withToken = false, retryTransport = false, PairDeviceResponse.serializer())
        storeToken(resp.token)
        return resp
    }

    /** `POST /devices/token` (§4); normally called implicitly. */
    fun refreshToken(): DeviceTokenResponse {
        val resp = dpopJson("POST", "/devices/token", "{}", withToken = false, retryTransport = true, DeviceTokenResponse.serializer())
        storeToken(resp)
        return resp
    }

    /** Scopes of the current token (fetches one if needed). */
    fun scopes(): List<String> = currentToken().scopes

    private fun storeToken(t: DeviceTokenResponse) {
        synchronized(tokenLock) {
            token = CachedToken(t.accessToken, clockMillis() + t.expiresIn * 1000, t.scopes)
        }
    }

    private fun currentToken(): CachedToken {
        synchronized(tokenLock) {
            val t = token
            if (t != null && t.expiresAtMillis - clockMillis() > TOKEN_REFRESH_MARGIN_MILLIS) return t
        }
        refreshToken()
        synchronized(tokenLock) {
            return token ?: throw IOException("token refresh produced no token")
        }
    }

    private fun invalidateToken(value: String) {
        synchronized(tokenLock) {
            if (token?.value == value) token = null
        }
    }

    // ---- device API ---------------------------------------------------------------

    override fun checkUploads(items: List<UploadCheckItem>): List<UploadCheckResult> {
        require(items.size in 1..MAX_CHECK_ITEMS) { "1..$MAX_CHECK_ITEMS items per check" }
        val body = WireJson.encodeToString(UploadCheckRequest.serializer(), UploadCheckRequest(items))
        val resp = dpopJson("POST", "/uploads/check", body, withToken = true, retryTransport = true, UploadCheckResponse.serializer())
        if (resp.items.size != items.size) throw IOException("check returned ${resp.items.size} results for ${items.size} items")
        return resp.items
    }

    override fun createUpload(request: CreateUploadRequest): CreateUploadResult {
        val body = WireJson.encodeToString(CreateUploadRequest.serializer(), request)
        return dpopCall("POST", "/uploads", body, withToken = true, retryTransport = true, http) { resp, text ->
            val obj = parseObject(text)
            when (obj["state"]?.jsonPrimitive?.content) {
                "created" -> {
                    val uploadToken = resp.header(UPLOAD_TOKEN)
                        ?: throw IOException("201 created without an Upload-Token header")
                    CreateUploadResult.Created(
                        id = obj.long("id"),
                        offset = obj.long("offset"),
                        expires = obj["expires"]?.jsonPrimitive?.content ?: "",
                        token = uploadToken,
                    )
                }
                // An id or an opaque negative per-link handle (§6.2); tolerated when absent.
                "known" -> CreateUploadResult.Known(obj["media_id"]?.jsonPrimitive?.longOrNull)
                else -> throw IOException("unexpected POST /uploads state")
            }
        }
    }

    override fun uploadOffset(id: Long, uploadToken: String): Long {
        val req = Request.Builder().url(origin.apiUrl("/uploads/$id")).head().header(UPLOAD_TOKEN, uploadToken).build()
        http.newCall(req).execute().use { resp ->
            if (!resp.isSuccessful) throw errorFrom(resp, null)
            return resp.header(UPLOAD_OFFSET)?.toLongOrNull()
                ?: throw IOException("HEAD without a valid Upload-Offset")
        }
    }

    override fun appendUpload(id: Long, uploadToken: String, offset: Long, chunk: ChunkSource): Long {
        val body = object : RequestBody() {
            override fun contentType(): MediaType = OFFSET_OCTET_STREAM
            override fun contentLength(): Long = chunk.length
            override fun writeTo(sink: BufferedSink) {
                val out = sink.outputStream()
                chunk.writeTo(out)
                out.flush()
            }
        }
        val req = Request.Builder().url(origin.apiUrl("/uploads/$id"))
            .patch(body)
            .header(UPLOAD_TOKEN, uploadToken)
            .header(UPLOAD_OFFSET, offset.toString())
            .build()
        http.newCall(req).execute().use { resp ->
            if (!resp.isSuccessful) throw errorFrom(resp, resp.body.string())
            return resp.header(UPLOAD_OFFSET)?.toLongOrNull()
                ?: throw IOException("PATCH without a valid Upload-Offset")
        }
    }

    override fun finishUpload(id: Long, uploadToken: String): FinishUploadResponse {
        val req = Request.Builder().url(origin.apiUrl("/uploads/$id/finish"))
            .post(ByteArray(0).toRequestBody(null))
            .header(UPLOAD_TOKEN, uploadToken)
            .build()
        finishHttp.newCall(req).execute().use { resp ->
            val text = resp.body.string()
            if (!resp.isSuccessful) throw errorFrom(resp, text)
            return decode(FinishUploadResponse.serializer(), text)
        }
    }

    override fun discardUpload(id: Long, uploadToken: String) {
        val req = Request.Builder().url(origin.apiUrl("/uploads/$id")).delete().header(UPLOAD_TOKEN, uploadToken).build()
        http.newCall(req).execute().use { resp ->
            if (!resp.isSuccessful) throw errorFrom(resp, resp.body.string())
        }
    }

    /**
     * `DELETE /devices/self`. Throws [DeviceRevokedException] when the server no longer
     * knows the device (already revoked: `invalid_token` → token refresh → `device_revoked`).
     * Not retried after a transport error beyond one attempt, with a short overall timeout.
     */
    override fun revokeSelf() {
        dpopCall("DELETE", "/devices/self", null, withToken = true, retryTransport = false, client = shortHttp) { _, _ -> }
        synchronized(tokenLock) { token = null }
    }

    override fun syncState(): SyncStateResponse =
        dpopJson("GET", "/sync/state", null, withToken = true, retryTransport = true, SyncStateResponse.serializer())

    override fun syncAssets(request: SyncAssetsRequest): SyncAssetsResponse {
        val body = WireJson.encodeToString(SyncAssetsRequest.serializer(), request)
        return dpopJson("POST", "/sync/assets", body, withToken = true, retryTransport = true, SyncAssetsResponse.serializer())
    }

    // ---- DPoP request machinery ----------------------------------------------------

    private fun <T> dpopJson(
        method: String,
        path: String,
        jsonBody: String?,
        withToken: Boolean,
        retryTransport: Boolean,
        serializer: KSerializer<T>,
    ): T = dpopCall(method, path, jsonBody, withToken, retryTransport, http) { _, text -> decode(serializer, text) }

    /**
     * One logical request: at most one nonce retry, one token-refresh retry, one
     * clock-skew retry and (when [retryTransport]) one transport retry — each attempt
     * with a fresh proof.
     */
    private fun <T> dpopCall(
        method: String,
        path: String,
        jsonBody: String?,
        withToken: Boolean,
        retryTransport: Boolean,
        client: OkHttpClient = http,
        parse: (Response, String) -> T,
    ): T {
        var nonceRetried = false
        var tokenRetried = false
        var skewRetried = false
        var transportRetried = !retryTransport
        while (true) {
            val accessToken = if (withToken) currentToken().value else null
            val url = origin.apiUrl(path)
            val builder = Request.Builder().url(url)
            val body = jsonBody?.toRequestBody(JSON)
            builder.method(method, body)
            val encodedPath = builder.build().url.encodedPath
            val proof = proofs.build(method, DpopProofBuilder.htu(origin.value, encodedPath), nonce, accessToken)
            builder.header("DPoP", proof)
            if (accessToken != null) builder.header("Authorization", "DPoP $accessToken")
            val response = try {
                client.newCall(builder.build()).execute()
            } catch (e: IOException) {
                if (!transportRetried) {
                    transportRetried = true
                    continue
                }
                throw e
            }
            response.use { resp ->
                resp.header(DPOP_NONCE)?.let { if (it.isNotEmpty() && it.length <= 128) nonce = it }
                val text = resp.body.string()
                if (resp.isSuccessful) return parse(resp, text)
                val err = errorFrom(resp, text)
                when {
                    err.code == ErrorCodes.USE_DPOP_NONCE && !nonceRetried -> nonceRetried = true
                    err.code == ErrorCodes.INVALID_TOKEN && withToken && !tokenRetried -> {
                        tokenRetried = true
                        accessToken?.let(::invalidateToken)
                    }
                    err.code == ErrorCodes.INVALID_DPOP_PROOF && !skewRetried && adjustSkew(resp) -> skewRetried = true
                    else -> throw err // DeviceRevokedException included
                }
            }
        }
    }

    /**
     * When a proof is rejected and the server's `Date` is far from our clock, the phone's
     * clock is probably wrong (`iat` outside the 60 s skew): correct `iat` by the
     * difference. Returns whether a correction was made.
     */
    private fun adjustSkew(resp: Response): Boolean {
        val serverMillis = resp.headers.getDate("Date")?.time ?: return false
        val diff = (serverMillis - clockMillis()) / 1000
        if (abs(diff - skewSeconds) <= SKEW_TOLERANCE_SECONDS) return false
        skewSeconds = diff
        return true
    }

    private fun <T> decode(serializer: KSerializer<T>, text: String): T = try {
        WireJson.decodeFromString(serializer, text)
    } catch (e: SerializationException) {
        throw IOException("malformed response: ${e.message}", e)
    } catch (e: IllegalArgumentException) {
        throw IOException("malformed response: ${e.message}", e)
    }

    private fun parseObject(text: String): JsonObject = try {
        WireJson.parseToJsonElement(text).jsonObject
    } catch (e: SerializationException) {
        throw IOException("malformed response", e)
    } catch (e: IllegalArgumentException) {
        throw IOException("malformed response", e)
    }

    private fun JsonObject.long(name: String): Long =
        this[name]?.jsonPrimitive?.longOrNull ?: throw IOException("response lacks '$name'")

    companion object {
        const val UPLOAD_TOKEN = "Upload-Token"
        const val UPLOAD_OFFSET = "Upload-Offset"
        const val DPOP_NONCE = "DPoP-Nonce"
        const val MAX_CHECK_ITEMS = 500
        const val TOKEN_REFRESH_MARGIN_MILLIS = 60_000L
        const val FINISH_TIMEOUT_SECONDS = 180L
        const val SHORT_CALL_TIMEOUT_SECONDS = 20L
        private const val SKEW_TOLERANCE_SECONDS = 30L
        private val JSON = "application/json".toMediaType()
        val OFFSET_OCTET_STREAM = "application/offset+octet-stream".toMediaType()

        fun defaultHttpClient(): OkHttpClient = OkHttpClient.Builder()
            .connectTimeout(20, TimeUnit.SECONDS)
            .readTimeout(90, TimeUnit.SECONDS)
            .writeTimeout(90, TimeUnit.SECONDS)
            .followRedirects(false)
            .build()

        /** Maps an error response (body may be absent, as for `HEAD`) to an [ApiException]. */
        fun errorFrom(resp: Response, text: String?): ApiException {
            val envelope = text?.takeIf { it.isNotBlank() }?.let {
                try {
                    WireJson.decodeFromString(ErrorEnvelope.serializer(), it).error
                } catch (_: SerializationException) {
                    null
                } catch (_: IllegalArgumentException) {
                    null
                }
            }
            val code = envelope?.code ?: wwwAuthenticateError(resp) ?: codeForStatus(resp)
            val details = envelope?.details as? JsonObject
            val retryAfter = resp.header("Retry-After")?.let { v ->
                v.trim().toLongOrNull() ?: resp.headers.getDate("Retry-After")?.let { d ->
                    ((d.time - System.currentTimeMillis()) / 1000).coerceAtLeast(0)
                }
            }
            val offset = resp.header(UPLOAD_OFFSET)?.toLongOrNull()
            val message = envelope?.message ?: resp.message
            return if (code == ErrorCodes.DEVICE_REVOKED) {
                DeviceRevokedException(resp.code, message)
            } else {
                ApiException(resp.code, code, message, details, retryAfter, offset)
            }
        }

        private val WWW_AUTH_ERROR = Regex("""error="([a-z_]+)"""")

        private fun wwwAuthenticateError(resp: Response): String? =
            resp.headers("WWW-Authenticate").firstNotNullOfOrNull { WWW_AUTH_ERROR.find(it)?.groupValues?.get(1) }

        /** Status-only mapping, for bodiless responses (`HEAD`, proxies). */
        private fun codeForStatus(resp: Response): String {
            val uploadRoute = resp.request.header(UPLOAD_TOKEN) != null
            return when (resp.code) {
                401 -> if (uploadRoute) ErrorCodes.UPLOAD_TOKEN_INVALID else "unauthenticated"
                403 -> ErrorCodes.FORBIDDEN
                404 -> ErrorCodes.NOT_FOUND
                409 -> ErrorCodes.CONFLICT
                410 -> ErrorCodes.UPLOAD_EXPIRED
                413 -> ErrorCodes.UPLOAD_SIZE_EXCEEDED
                429 -> ErrorCodes.RATE_LIMITED
                503 -> ErrorCodes.SERVICE_UNAVAILABLE
                507 -> ErrorCodes.INSUFFICIENT_STORAGE
                else -> ErrorCodes.UNKNOWN
            }
        }
    }
}
