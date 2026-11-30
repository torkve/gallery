package org.gallery.android.core.api

import kotlinx.serialization.json.JsonObject
import kotlinx.serialization.json.jsonPrimitive
import kotlinx.serialization.json.longOrNull
import java.io.IOException

/**
 * A non-2xx answer. [code] is the envelope's `error.code` (PROTOCOL.md §0: clients branch
 * on it, never on the message); `HEAD` errors carry no body, so their [code] is derived
 * from the status alone.
 */
open class ApiException(
    val status: Int,
    val code: String,
    message: String,
    /** `error.details`, if any. */
    val details: JsonObject? = null,
    /** `Retry-After` seconds (429, 503). */
    val retryAfterSeconds: Long? = null,
    /** `Upload-Offset` response header (409 offset mismatch). */
    val uploadOffsetHeader: Long? = null,
) : IOException("HTTP $status $code: $message") {
    /** The server's offset from `details.offset` or the `Upload-Offset` header. */
    val serverOffset: Long?
        get() = details?.get("offset")?.jsonPrimitive?.longOrNull ?: uploadOffsetHeader

    override fun toString(): String = "ApiException(status=$status, code=$code)"
}

/** `401 device_revoked`: the key is no longer accepted; local pairing must be discarded. */
class DeviceRevokedException(status: Int, message: String) : ApiException(status, ErrorCodes.DEVICE_REVOKED, message)

/** Error codes the phone branches on (docs/API.md §Error codes). */
object ErrorCodes {
    const val USE_DPOP_NONCE = "use_dpop_nonce"
    const val INVALID_DPOP_PROOF = "invalid_dpop_proof"
    const val INVALID_TOKEN = "invalid_token"
    const val DEVICE_REVOKED = "device_revoked"
    const val PAIRING_CODE_INVALID = "pairing_code_invalid"
    const val ALREADY_EXISTS = "already_exists"
    const val VALIDATION_FAILED = "validation_failed"
    const val RATE_LIMITED = "rate_limited"
    const val SCOPE_MISSING = "scope_missing"
    const val FORBIDDEN = "forbidden"
    const val CONFLICT = "conflict"
    const val NOT_FOUND = "not_found"
    const val UPLOAD_TOKEN_INVALID = "upload_token_invalid"
    const val UPLOAD_OFFSET_MISMATCH = "upload_offset_mismatch"
    const val UPLOAD_INCOMPLETE = "upload_incomplete"
    const val UPLOAD_HASH_MISMATCH = "upload_hash_mismatch"
    const val UPLOAD_SIZE_EXCEEDED = "upload_size_exceeded"
    const val UPLOAD_EXPIRED = "upload_expired"
    const val CONTENT_IGNORED = "content_ignored"
    const val UNSUPPORTED_FORMAT = "unsupported_format"
    const val UNSUPPORTED_MEDIA_TYPE = "unsupported_media_type"
    const val INSUFFICIENT_STORAGE = "insufficient_storage"
    const val QUOTA_EXCEEDED = "quota_exceeded"
    const val DELETE_CAP_EXCEEDED = "delete_cap_exceeded"
    const val SERVICE_UNAVAILABLE = "service_unavailable"
    const val UNKNOWN = "unknown"
}

/** A server-wide "come back later": `429` or `503`, honouring `Retry-After` (PROTOCOL.md §0). */
val ApiException.isServerBusy: Boolean
    get() = status == 429 || status == 503 || code == ErrorCodes.RATE_LIMITED || code == ErrorCodes.SERVICE_UNAVAILABLE

/** How long to wait after a busy answer: at least `Retry-After`, else [defaultMillis]. */
fun ApiException.busyDelayMillis(defaultMillis: Long): Long =
    retryAfterSeconds?.let { (it.coerceAtLeast(1)) * 1000 } ?: defaultMillis
