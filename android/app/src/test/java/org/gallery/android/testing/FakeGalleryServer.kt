package org.gallery.android.testing

import kotlinx.serialization.json.Json
import kotlinx.serialization.json.JsonArray
import kotlinx.serialization.json.JsonNull
import kotlinx.serialization.json.JsonObject
import kotlinx.serialization.json.JsonPrimitive
import kotlinx.serialization.json.buildJsonArray
import kotlinx.serialization.json.buildJsonObject
import kotlinx.serialization.json.jsonArray
import kotlinx.serialization.json.jsonObject
import kotlinx.serialization.json.jsonPrimitive
import kotlinx.serialization.json.long
import kotlinx.serialization.json.put
import okhttp3.mockwebserver.Dispatcher
import okhttp3.mockwebserver.MockResponse
import okhttp3.mockwebserver.MockWebServer
import okhttp3.mockwebserver.RecordedRequest
import okhttp3.mockwebserver.SocketPolicy
import org.gallery.android.core.crypto.Base64Url
import org.gallery.android.core.crypto.EcPublicJwk
import org.gallery.android.core.crypto.Hex
import java.io.ByteArrayOutputStream
import java.security.MessageDigest
import java.text.SimpleDateFormat
import java.util.Date
import java.util.Locale
import java.util.TimeZone
import java.util.concurrent.atomic.AtomicInteger

/**
 * An in-memory implementation of the server side of PROTOCOL.md (pairing, DPoP with
 * nonces and replay cache, tokens, self-revocation, check/create/HEAD/PATCH/finish/
 * DELETE uploads, sync with per-item outcomes), written independently of the client:
 * proofs are verified with the JDK's P1363 ES256 verifier. It follows the final
 * protocol: content this device did not create is answered without its media id (no
 * `media_id` in `check`, an opaque negative per-link handle for `known`/`duplicate`,
 * none in sync results); `/sync/assets` rejects items one by one (`rejected` +
 * `reason`) and stores the cursor only when nothing was rejected (a final `not_owner`
 * does not count). Test hooks inject the failures the client must survive.
 */
class FakeGalleryServer : Dispatcher() {
    val server = MockWebServer()
    lateinit var origin: String
        private set

    /** Server clock in Unix seconds (tests may skew it). */
    @Volatile var nowSeconds: () -> Long = { System.currentTimeMillis() / 1000 }
    var skewSeconds = 60L
    var pairingCode = "M3T7Q2KXW9ZB4RFD8YHN6CPA5E"
    var tokenLifetime = 600L

    // ---- state -------------------------------------------------------------------------
    private val nonceCounter = AtomicInteger()
    private val validNonces = LinkedHashSet<String>()
    private var currentNonce = newNonce()
    private val seenJti = HashSet<String>()
    private val tokens = HashMap<String, String>() // token -> jkt
    private var tokenCounter = 0
    val devices = HashMap<String, Long>() // jkt -> device id
    val revoked = HashSet<String>()
    var pairedJwk: EcPublicJwk? = null

    class Upload(val id: Long, val sha256: String, val size: Long, var token: String, val jkt: String) {
        val bytes = ByteArrayOutputStream()
        var finished = false
        var mediaId: Long? = null
        var duplicate = false
        var clientMeta: JsonObject? = null
    }

    val uploads = LinkedHashMap<Long, Upload>()
    private var uploadCounter = 900L
    private var mediaCounter = 1300L
    /** sha -> media id. Seeded entries are content uploaded by someone else. */
    val library = HashMap<String, Long>()
    /** media id -> thumbprint of the device whose upload created it. */
    val createdBy = HashMap<Long, String>()
    val ignored = HashSet<String>()
    val links = ArrayList<JsonObject>() // client_meta of POST /uploads calls
    val syncCalls = ArrayList<JsonObject>()

    /** One asset link (device, local_id) and the per-link state sync deltas changed. */
    data class Link(
        val mediaId: Long,
        val owned: Boolean,
        var albums: List<String>? = null,
        var albumIds: List<String>? = null,
        var favorite: Boolean? = null,
        var edited: Boolean? = null,
    )

    /** local_id -> link of the (single) test device. */
    val assetLinks = LinkedHashMap<String, Link>()
    val linkedLocalIds: Set<String> get() = assetLinks.keys
    val trashed = HashSet<Long>()
    /** The cursor `/sync/assets` stored (`GET /sync/state` returns it). */
    var storedCursor: String? = null
    /** "outcome[:reason]" to report for a local id instead of the computed one (unknown outcomes). */
    val forcedOutcome = HashMap<String, String>()
    val discardedUploads = ArrayList<Long>()
    /** Leave `media_id` out of `known`/`duplicate` answers for others' content (robustness). */
    var omitHandles = false
    var syncRules: JsonObject = buildJsonObject {
        put("album_tag_root", "Albums")
        put("favorite", "rating5")
        put("upload_hidden", false)
        put("screenshots", "include")
        put("propagate_deletions", false)
        put("max_deletions_per_call", 50)
    }

    // ---- observation -------------------------------------------------------------------
    val requests = ArrayList<String>() // "METHOD /path"
    val proofs = ArrayList<JsonObject>() // payloads of verified proofs
    var nonceRejections = 0
    var proofFailures = ArrayList<String>()

    // ---- failure hooks -------------------------------------------------------------------
    /** Next PATCH keeps only this many bytes and then drops the connection. */
    var dropNextPatchAfter: Int? = null
    /** Next finish is processed but the connection drops before the response. */
    var dropNextFinish = false
    /** Next PATCH answers 409 offset mismatch without storing anything. */
    var offsetMismatchOnce = false
    /** Invalidate every upload token before the next PATCH. */
    var invalidateUploadTokensBeforeNextPatch = false
    /** Answer the next POST /uploads with this status/code. */
    var failNextCreate: Pair<Int, String>? = null
    var retryAfterSeconds: Long? = null
    /**
     * Answer the next request of a route ("METHOD /path" without `/api/v1`, e.g.
     * "POST /sync/assets", "PATCH /uploads/901") with this status/code before any other
     * check — like the global request limits (429/503 with [retryAfterSeconds]).
     */
    val failNext = HashMap<String, Pair<Int, String>>()

    fun start(): FakeGalleryServer {
        server.dispatcher = this
        server.start()
        origin = server.url("/").toString().trimEnd('/')
        return this
    }

    fun stop() = server.shutdown()

    fun rotateNonce() = synchronized(this) {
        validNonces.clear()
        currentNonce = newNonce()
    }

    fun expireAllTokens() = synchronized(this) { tokens.clear() }

    /** Registers [jwk] as an already paired device and returns its token-less state. */
    fun registerDevice(jwk: EcPublicJwk) = synchronized(this) {
        devices[jwk.thumbprint()] = 3
    }

    fun issueTokenFor(jwk: EcPublicJwk): String = synchronized(this) { issueToken(jwk.thumbprint()) }

    private fun newNonce(): String = ("n_" + nonceCounter.incrementAndGet() + "_q").also { validNonces += it }

    private fun issueToken(jkt: String): String = "gat_test_${++tokenCounter}".also { tokens[it] = jkt }

    // ---- dispatch ----------------------------------------------------------------------

    override fun dispatch(request: RecordedRequest): MockResponse = synchronized(this) {
        val path = request.requestUrl!!.encodedPath
        val method = request.method!!
        requests += "$method $path"
        try {
            route(method, path, request)
        } catch (e: Exception) {
            MockResponse().setResponseCode(500).setBody(error("internal", e.toString()))
        }
    }

    private fun route(method: String, path: String, req: RecordedRequest): MockResponse {
        val p = path.removePrefix("/api/v1")
        failNext.remove("$method $p")?.let { (status, code) ->
            val r = if (method == "HEAD") MockResponse().setResponseCode(status) else errorResponse(status, code)
            retryAfterSeconds?.let { r.setHeader("Retry-After", it.toString()) }
            return r
        }
        return when {
            method == "DELETE" && p == "/devices/self" -> dpop(req, needToken = true) { proof -> revokeSelf(proof) }
            method == "POST" && p == "/devices/pair" -> dpop(req, needToken = false) { proof -> pair(req, proof) }
            method == "POST" && p == "/devices/token" -> dpop(req, needToken = false) { proof -> token(proof) }
            method == "POST" && p == "/uploads/check" -> dpop(req, needToken = true) { proof -> check(req, proof) }
            method == "POST" && p == "/uploads" -> dpop(req, needToken = true) { proof -> create(req, proof) }
            method == "GET" && p == "/sync/state" -> dpop(req, needToken = true) { syncState() }
            method == "POST" && p == "/sync/assets" -> dpop(req, needToken = true) { syncAssets(req) }
            Regex("^/uploads/(\\d+)$").matches(p) && method == "HEAD" -> head(req, p.substringAfterLast('/').toLong())
            Regex("^/uploads/(\\d+)$").matches(p) && method == "PATCH" -> patch(req, p.substringAfterLast('/').toLong())
            Regex("^/uploads/(\\d+)$").matches(p) && method == "DELETE" -> discard(req, p.substringAfterLast('/').toLong())
            Regex("^/uploads/(\\d+)/finish$").matches(p) && method == "POST" ->
                finish(req, p.removeSuffix("/finish").substringAfterLast('/').toLong())
            else -> MockResponse().setResponseCode(404).setBody(error("not_found", "no route"))
        }
    }

    private class Proof(val jkt: String, val jwk: JsonObject)

    private fun dateHeader(): String = SimpleDateFormat("EEE, dd MMM yyyy HH:mm:ss 'GMT'", Locale.US)
        .apply { timeZone = TimeZone.getTimeZone("GMT") }.format(Date(nowSeconds() * 1000))

    private fun dpopError(code: String, status: Int = 401): MockResponse = MockResponse().setResponseCode(status)
        .setHeader("WWW-Authenticate", "DPoP error=\"$code\", algs=\"ES256\"")
        .setHeader("DPoP-Nonce", currentNonce)
        .setHeader("Date", dateHeader())
        .setBody(error(code, code))

    /** PROTOCOL.md §2.2–2.3 checks in the server's order: syntax → nonce → signature → htm/htu → iat → ath → replay. */
    private fun dpop(req: RecordedRequest, needToken: Boolean, handler: (Proof) -> MockResponse): MockResponse {
        val compact = req.getHeader("DPoP") ?: return fail("missing DPoP header")
        val parts = compact.split('.')
        if (parts.size != 3) return fail("not a compact JWS")
        val header = parseB64Json(parts[0]) ?: return fail("header not JSON")
        val payload = parseB64Json(parts[1]) ?: return fail("payload not JSON")
        if (header["typ"]?.jsonPrimitive?.content != "dpop+jwt") return fail("typ")
        if (header["alg"]?.jsonPrimitive?.content != "ES256") return fail("alg")
        val jwk = header["jwk"]?.jsonObject ?: return fail("jwk")
        if (jwk.keys != setOf("kty", "crv", "x", "y")) return fail("jwk members ${jwk.keys}")
        if (jwk["kty"]!!.jsonPrimitive.content != "EC" || jwk["crv"]!!.jsonPrimitive.content != "P-256") return fail("jwk kind")
        val x = jwk["x"]!!.jsonPrimitive.content
        val y = jwk["y"]!!.jsonPrimitive.content
        if ((Base64Url.decode(x)?.size ?: 0) != 32 || (Base64Url.decode(y)?.size ?: 0) != 32) return fail("jwk coordinate size")
        val nonce = payload["nonce"]?.jsonPrimitive?.content
        if (nonce == null || nonce !in validNonces) {
            nonceRejections++
            return dpopError("use_dpop_nonce")
        }
        val sig = Base64Url.decode(parts[2]) ?: return fail("signature encoding")
        if (sig.size != 64) return fail("signature is not R||S")
        val key = SoftwareDeviceKey.publicKeyFromJwk(x, y)
        if (!SoftwareDeviceKey.verifyRaw(key, (parts[0] + "." + parts[1]).toByteArray(Charsets.US_ASCII), sig)) return fail("bad signature")
        if (payload["htm"]?.jsonPrimitive?.content != req.method) return fail("htm")
        val expectedHtu = origin + req.requestUrl!!.encodedPath
        if (payload["htu"]?.jsonPrimitive?.content != expectedHtu) return fail("htu ${payload["htu"]} != $expectedHtu")
        val iat = payload["iat"]?.jsonPrimitive?.long ?: return fail("iat")
        if (kotlin.math.abs(nowSeconds() - iat) > skewSeconds) return fail("iat skew")
        val jti = payload["jti"]?.jsonPrimitive?.content ?: return fail("jti")
        if (jti.length > 64 || (Base64Url.decode(jti)?.size ?: 0) < 16) return fail("jti format")
        val jkt = EcPublicJwk(x = x, y = y).thumbprint()
        if (needToken) {
            val auth = req.getHeader("Authorization") ?: return dpopError("invalid_token")
            if (!auth.startsWith("DPoP ")) return dpopError("invalid_token")
            val token = auth.removePrefix("DPoP ")
            val expectedAth = Base64Url.encode(MessageDigest.getInstance("SHA-256").digest(token.toByteArray(Charsets.US_ASCII)))
            if (payload["ath"]?.jsonPrimitive?.content != expectedAth) return fail("ath")
            val bound = tokens[token] ?: return dpopError("invalid_token")
            if (bound != jkt) return dpopError("invalid_token")
            if (jkt in revoked) return dpopError("device_revoked")
        } else if (payload.containsKey("ath")) {
            return fail("unexpected ath")
        }
        if (!seenJti.add("$jkt/$jti")) return fail("jti replay")
        proofs += payload
        return handler(Proof(jkt, jwk))
            .setHeader("DPoP-Nonce", currentNonce)
            .setHeader("Date", dateHeader())
    }

    private fun fail(why: String): MockResponse {
        proofFailures += why
        return dpopError("invalid_dpop_proof")
    }

    private fun parseB64Json(part: String): JsonObject? {
        if (part.contains('=')) return null
        val bytes = Base64Url.decode(part) ?: return null
        return try {
            Json.parseToJsonElement(bytes.toString(Charsets.UTF_8)).jsonObject
        } catch (_: Exception) {
            null
        }
    }

    private fun json(status: Int, body: JsonObject) =
        MockResponse().setResponseCode(status).setHeader("Content-Type", "application/json").setBody(body.toString())

    private fun error(code: String, message: String, details: JsonObject? = null): String = buildJsonObject {
        put("error", buildJsonObject {
            put("code", code)
            put("message", message)
            if (details != null) put("details", details)
        })
    }.toString()

    private fun errorResponse(status: Int, code: String, details: JsonObject? = null) =
        MockResponse().setResponseCode(status).setHeader("Content-Type", "application/json").setBody(error(code, code, details))

    private fun body(req: RecordedRequest): JsonObject = Json.parseToJsonElement(req.body.readUtf8()).jsonObject

    // ---- routes ------------------------------------------------------------------------

    private fun pair(req: RecordedRequest, proof: Proof): MockResponse {
        val b = body(req)
        if (b["public_key_jwk"]?.jsonObject != proof.jwk) return fail("public_key_jwk differs from the proof jwk")
        if (b["code"]?.jsonPrimitive?.content != pairingCode) return errorResponse(401, "pairing_code_invalid")
        if (proof.jkt in devices) return errorResponse(409, "already_exists")
        if (b["platform"]?.jsonPrimitive?.content != "android") return errorResponse(422, "validation_failed")
        devices[proof.jkt] = 3
        pairingCode = "USED" // single use
        pairedJwk = EcPublicJwk(x = proof.jwk["x"]!!.jsonPrimitive.content, y = proof.jwk["y"]!!.jsonPrimitive.content)
        return json(201, buildJsonObject {
            put("device_id", 3)
            put("user", buildJsonObject {
                put("id", 1); put("username", "anna"); put("display_name", "Анна"); put("role", "admin")
            })
            put("token", tokenBody(issueToken(proof.jkt)))
        }).setHeader("Cache-Control", "no-store")
    }

    private fun tokenBody(t: String) = buildJsonObject {
        put("access_token", t)
        put("token_type", "DPoP")
        put("expires_in", tokenLifetime)
        put("scopes", buildJsonArray { add(JsonPrimitive("upload")); add(JsonPrimitive("sync")) })
    }

    private fun token(proof: Proof): MockResponse {
        if (proof.jkt !in devices || proof.jkt in revoked) return dpopError("device_revoked")
        return json(200, tokenBody(issueToken(proof.jkt))).setHeader("Cache-Control", "no-store")
    }

    private fun check(req: RecordedRequest, proof: Proof): MockResponse {
        val items = body(req)["items"]!!.jsonArray
        val out = buildJsonArray {
            for (it in items) {
                val o = it.jsonObject
                val sha = o["sha256"]!!.jsonPrimitive.content
                val size = o["size"]!!.jsonPrimitive.long
                val partial = uploads.values.firstOrNull { u -> u.sha256 == sha && !u.finished }
                add(buildJsonObject {
                    put("sha256", sha)
                    put("size", size)
                    when {
                        sha in ignored -> { put("status", "known"); put("ignored", true) }
                        sha in library -> {
                            put("status", "known")
                            // Only for an item this device's own upload created (§6.1).
                            val media = library[sha]!!
                            if (createdBy[media] == proof.jkt) put("media_id", media)
                            put("ignored", false)
                        }
                        partial != null -> { put("status", "partial"); put("upload_id", partial.id); put("offset", partial.bytes.size().toLong()) }
                        else -> put("status", "new")
                    }
                })
            }
        }
        return json(200, buildJsonObject { put("items", out) })
    }

    /** The opaque per-link handle of §6.2: negative, stable, derived from device and key. */
    fun linkHandle(jkt: String, key: String): Long = -((("$jkt/$key").hashCode().toLong() and 0x7fffffff) + 1)

    private fun recordLink(localId: String?, media: Long, owned: Boolean) {
        if (localId == null) return
        val old = assetLinks[localId]
        assetLinks[localId] = if (old != null && old.mediaId == media) old else Link(media, owned)
    }

    private fun create(req: RecordedRequest, proof: Proof): MockResponse {
        failNextCreate?.let { (status, code) ->
            failNextCreate = null
            val r = errorResponse(status, code)
            retryAfterSeconds?.let { r.setHeader("Retry-After", it.toString()) }
            return r
        }
        val b = body(req)
        val sha = b["sha256"]!!.jsonPrimitive.content
        val size = b["size"]!!.jsonPrimitive.long
        val meta = b["client_meta"]?.jsonObject ?: JsonObject(emptyMap())
        links += meta
        val localId = meta["local_id"]?.jsonPrimitive?.content
        if (sha in ignored) return errorResponse(409, "content_ignored")
        library[sha]?.let { mediaId ->
            val owned = createdBy[mediaId] == proof.jkt
            recordLink(localId, mediaId, owned)
            val answer = if (owned) mediaId else linkHandle(proof.jkt, localId ?: sha)
            return json(200, buildJsonObject {
                put("state", "known")
                if (owned || !omitHandles) put("media_id", answer)
            })
        }
        val existing = uploads.values.firstOrNull { it.sha256 == sha && !it.finished }
        val u = if (existing != null) {
            existing.token = "upt_${existing.id}_${System.nanoTime()}" // re-issue invalidates the old token
            existing
        } else {
            val id = ++uploadCounter
            Upload(id, sha, size, "upt_${id}_${System.nanoTime()}", proof.jkt).also { uploads[id] = it }
        }
        u.clientMeta = meta
        return json(201, buildJsonObject {
            put("state", "created")
            put("id", u.id)
            put("offset", u.bytes.size().toLong())
            put("expires", "2099-01-01T00:00:00Z")
        }).setHeader("Upload-Token", u.token)
    }

    private fun tokenUpload(req: RecordedRequest, id: Long): Upload? {
        val u = uploads[id] ?: return null
        return if (req.getHeader("Upload-Token") == u.token) u else null
    }

    private fun head(req: RecordedRequest, id: Long): MockResponse {
        val u = tokenUpload(req, id) ?: return MockResponse().setResponseCode(401)
        return MockResponse().setResponseCode(200)
            .setHeader("Upload-Offset", u.bytes.size().toString())
            .setHeader("Upload-Length", u.size.toString())
            .setHeader("Cache-Control", "no-store")
    }

    private fun patch(req: RecordedRequest, id: Long): MockResponse {
        if (invalidateUploadTokensBeforeNextPatch) {
            invalidateUploadTokensBeforeNextPatch = false
            uploads.values.forEach { it.token = "revoked_${it.id}" }
        }
        val u = tokenUpload(req, id) ?: return errorResponse(401, "upload_token_invalid")
        if (req.getHeader("Content-Type") != "application/offset+octet-stream") return errorResponse(415, "unsupported_media_type")
        val offset = req.getHeader("Upload-Offset")?.toLongOrNull() ?: return errorResponse(400, "bad_request")
        val current = u.bytes.size().toLong()
        if (offsetMismatchOnce || offset != current) {
            offsetMismatchOnce = false
            req.body.readByteArray()
            return errorResponse(409, "upload_offset_mismatch", buildJsonObject { put("offset", current) })
                .setHeader("Upload-Offset", current.toString())
        }
        val data = req.body.readByteArray()
        if (current + data.size > u.size) return errorResponse(413, "upload_size_exceeded")
        dropNextPatchAfter?.let { keep ->
            dropNextPatchAfter = null
            u.bytes.write(data, 0, minOf(keep, data.size))
            return MockResponse().setSocketPolicy(SocketPolicy.DISCONNECT_AFTER_REQUEST)
        }
        u.bytes.write(data)
        if (u.bytes.size().toLong() == u.size) {
            val actual = Hex.encode(MessageDigest.getInstance("SHA-256").digest(u.bytes.toByteArray()))
            if (actual != u.sha256) {
                uploads.remove(u.id)
                return errorResponse(422, "upload_hash_mismatch")
            }
        }
        return MockResponse().setResponseCode(204).setHeader("Upload-Offset", u.bytes.size().toString())
    }

    private fun finish(req: RecordedRequest, id: Long): MockResponse {
        val u = tokenUpload(req, id) ?: return errorResponse(401, "upload_token_invalid")
        if (u.bytes.size().toLong() < u.size) {
            return errorResponse(409, "upload_incomplete", buildJsonObject { put("offset", u.bytes.size().toLong()) })
        }
        val localId = u.clientMeta?.get("local_id")?.jsonPrimitive?.content
        if (!u.finished) {
            u.finished = true
            val existing = library[u.sha256]
            val media = existing ?: ++mediaCounter
            if (existing == null) createdBy[media] = u.jkt
            library[u.sha256] = media
            u.mediaId = media
            u.duplicate = existing != null
            recordLink(localId, media, createdBy[media] == u.jkt)
        }
        if (dropNextFinish) {
            dropNextFinish = false
            return MockResponse().setSocketPolicy(SocketPolicy.DISCONNECT_AFTER_REQUEST)
        }
        val media = u.mediaId!!
        val owned = createdBy[media] == u.jkt
        val answer = if (owned) media else linkHandle(u.jkt, localId ?: "upload:${u.id}")
        return json(200, buildJsonObject {
            put("state", if (u.duplicate) "duplicate" else "imported")
            if (owned || !omitHandles) put("media_id", answer)
        })
    }

    private fun syncState() = json(200, buildJsonObject {
        put("device_id", 3)
        put("cursor", JsonPrimitive(storedCursor))
        put("rules", syncRules)
        put("server_time", "2024-05-17T09:30:00Z")
    })

    private fun revokeSelf(proof: Proof): MockResponse {
        revoked += proof.jkt
        tokens.entries.removeIf { it.value == proof.jkt }
        uploads.values.filter { it.jkt == proof.jkt }.forEach { it.token = "revoked_${it.id}" }
        return MockResponse().setResponseCode(204)
    }

    private fun discard(req: RecordedRequest, id: Long): MockResponse {
        val u = tokenUpload(req, id) ?: return errorResponse(401, "upload_token_invalid")
        if (u.finished) return errorResponse(409, "conflict")
        uploads.remove(id)
        discardedUploads += id
        return MockResponse().setResponseCode(204)
    }

    private fun JsonObject.str(name: String): String? = (this[name] as? JsonPrimitive)?.takeIf { it.isString }?.content
    private fun JsonObject.bool(name: String): Boolean? = (this[name] as? JsonPrimitive)?.content?.toBooleanStrictOrNull()
    private fun JsonObject.strings(name: String): List<String>? = (this[name] as? JsonArray)?.map { it.jsonPrimitive.content }

    /** PROTOCOL.md §7.2, per item: re-key → deletion → fields; outcomes per item. */
    private fun syncAssets(req: RecordedRequest): MockResponse {
        val b = body(req)
        syncCalls += b
        val assets = b["assets"]!!.jsonArray
        if (assets.size > 1000) return errorResponse(422, "validation_failed")
        val propagate = syncRules["propagate_deletions"]!!.jsonPrimitive.content == "true"
        val cap = syncRules["max_deletions_per_call"]!!.jsonPrimitive.long
        var deletions = 0L
        var anyRejected = false
        val results = JsonArray(assets.map { a ->
            val o = a.jsonObject
            val id = o.str("local_id") ?: ""
            var outcome: String
            var reason: String? = null
            var link: Link? = null
            run item@{
                val albums = o.strings("albums")
                val albumIds = o.strings("album_ids")
                if (id.isEmpty() || id.length > 255 || (albumIds != null && albumIds.size != (albums?.size ?: -1))) {
                    outcome = "rejected"; reason = "invalid"; return@item
                }
                val old = o.str("replaces_local_id")
                var rekeyed = false
                if (old != null && old != id) {
                    val from = assetLinks[old]
                    val to = assetLinks[id]
                    if (from != null) {
                        if (to != null && to.mediaId != from.mediaId) {
                            outcome = "rejected"; reason = "rekey_conflict"; return@item
                        }
                        assetLinks.remove(old)
                        assetLinks[id] = to ?: from
                        rekeyed = true
                    }
                }
                val l = assetLinks[id]
                if (l == null) {
                    outcome = "not_linked"; return@item
                }
                link = l
                if (o.bool("deleted") == true) {
                    outcome = when {
                        !propagate -> "ignored"
                        ++deletions > cap -> { reason = "delete_cap_exceeded"; "rejected" }
                        !l.owned -> "ignored"
                        !trashed.add(l.mediaId) -> if (rekeyed) "applied" else "unchanged"
                        else -> "applied"
                    }
                    return@item
                }
                var changed = rekeyed
                if (albums != null && (albums != l.albums || albumIds != l.albumIds)) {
                    l.albums = albums; l.albumIds = albumIds; changed = true
                }
                o.bool("favorite")?.let { if (it != l.favorite) { l.favorite = it; changed = true } }
                val creatorOnly = listOf("hidden", "edited", "burst_id", "taken_at", "location").filter { o[it] != null && o[it] !is JsonNull }
                if (creatorOnly.isNotEmpty() && !l.owned) {
                    outcome = "rejected"; reason = "not_owner"; return@item
                }
                o.bool("edited")?.let { if (it != l.edited) { l.edited = it; changed = true } }
                outcome = if (changed) "applied" else "unchanged"
            }
            forcedOutcome[id]?.let { f ->
                outcome = f.substringBefore(':')
                reason = f.substringAfter(':', "").ifEmpty { null }
            }
            if (outcome == "rejected" && reason != "not_owner") anyRejected = true
            buildJsonObject {
                put("local_id", id)
                put("outcome", outcome)
                link?.takeIf { it.owned }?.let { put("media_id", it.mediaId) }
                reason?.let { put("reason", it) }
            }
        })
        val sent = b["cursor"]?.let { (it as? JsonPrimitive)?.takeIf { p -> p.isString }?.content }
        if (sent != null && !anyRejected) storedCursor = sent
        return json(200, buildJsonObject { put("results", results); put("cursor", JsonPrimitive(storedCursor)) })
    }
}
