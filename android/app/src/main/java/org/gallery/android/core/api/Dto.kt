package org.gallery.android.core.api

import kotlinx.serialization.SerialName
import kotlinx.serialization.Serializable
import kotlinx.serialization.json.Json
import kotlinx.serialization.json.JsonElement
import org.gallery.android.core.crypto.EcPublicJwk

/**
 * Wire DTOs of `gallery_types::api` used by the phone (docs/API.md). Only the fields the
 * app reads or writes are modelled; unknown fields are ignored when decoding.
 */
val WireJson: Json = Json {
    ignoreUnknownKeys = true
    explicitNulls = false
    encodeDefaults = true
}

@Serializable
data class UserInfo(
    val id: Long,
    val username: String,
    @SerialName("display_name") val displayName: String,
    val role: String,
)

@Serializable
data class DeviceTokenResponse(
    @SerialName("access_token") val accessToken: String,
    @SerialName("token_type") val tokenType: String,
    @SerialName("expires_in") val expiresIn: Long,
    val scopes: List<String> = emptyList(),
)

@Serializable
data class PairDeviceRequest(
    val code: String,
    val name: String,
    val platform: String = "android",
    @SerialName("public_key_jwk") val publicKeyJwk: EcPublicJwk,
)

@Serializable
data class PairDeviceResponse(
    @SerialName("device_id") val deviceId: Long,
    val user: UserInfo,
    val token: DeviceTokenResponse,
)

@Serializable
data class UploadCheckItem(val sha256: String, val size: Long)

@Serializable
data class UploadCheckRequest(val items: List<UploadCheckItem>)

/**
 * One `/uploads/check` result; [status] is `known`, `partial` or `new`. [mediaId] is absent
 * for content this device did not create (PROTOCOL.md §6.1); the app never relies on it.
 */
@Serializable
data class UploadCheckResult(
    val sha256: String,
    val size: Long,
    val status: String,
    @SerialName("media_id") val mediaId: Long? = null,
    val ignored: Boolean = false,
    @SerialName("upload_id") val uploadId: Long? = null,
    val offset: Long? = null,
)

@Serializable
data class UploadCheckResponse(val items: List<UploadCheckResult>)

@Serializable
data class GeoPoint(val lat: Double, val lon: Double, val alt: Double? = null)

/** `client_meta` (API.md `ClientMeta`); every field optional. */
@Serializable
data class ClientMeta(
    val platform: String? = "android",
    @SerialName("local_id") val localId: String? = null,
    @SerialName("resource_role") val resourceRole: String? = null,
    @SerialName("original_file_name") val originalFileName: String? = null,
    val albums: List<String> = emptyList(),
    /** MediaStore bucket ids parallel to [albums] (same length and order). */
    @SerialName("album_ids") val albumIds: List<String> = emptyList(),
    val favorite: Boolean? = null,
    val screenshot: Boolean? = null,
    @SerialName("taken_at") val takenAt: String? = null,
    @SerialName("time_zone") val timeZone: String? = null,
    @SerialName("utc_offset_min") val utcOffsetMin: Int? = null,
)

@Serializable
data class CreateUploadRequest(
    val sha256: String,
    val size: Long,
    @SerialName("file_name") val fileName: String,
    val mtime: String? = null,
    @SerialName("client_meta") val clientMeta: ClientMeta = ClientMeta(),
)

/** `POST /uploads` outcome. */
sealed interface CreateUploadResult {
    /** 201: upload started or resumed; [token] is the `Upload-Token` header. */
    data class Created(val id: Long, val offset: Long, val expires: String, val token: String) : CreateUploadResult

    /**
     * 200: content already present; for a device the asset link was recorded. [mediaId] is
     * the media id only when this device created the item; otherwise an opaque negative
     * per-link handle (PROTOCOL.md §6.2). Stored as is, never used as a media id.
     */
    data class Known(val mediaId: Long?) : CreateUploadResult
}

/** `finish`: [state] `imported` or `duplicate`; [mediaId] as in [CreateUploadResult.Known]. */
@Serializable
data class FinishUploadResponse(
    val state: String,
    @SerialName("media_id") val mediaId: Long? = null,
)

@Serializable
data class SyncRules(
    @SerialName("album_tag_root") val albumTagRoot: String = "Albums",
    val favorite: String = "rating5",
    @SerialName("upload_hidden") val uploadHidden: Boolean = false,
    val screenshots: String = "include",
    @SerialName("propagate_deletions") val propagateDeletions: Boolean = false,
    @SerialName("max_deletions_per_call") val maxDeletionsPerCall: Int = 0,
)

@Serializable
data class SyncStateResponse(
    @SerialName("device_id") val deviceId: Long? = null,
    val cursor: String? = null,
    val rules: SyncRules,
    @SerialName("server_time") val serverTime: String,
)

/** One `AssetDelta`; absent (null) fields are "unchanged". */
@Serializable
data class AssetDelta(
    @SerialName("local_id") val localId: String,
    /** The asset's previous local id (MediaStore rebuild): the server moves its links first. */
    @SerialName("replaces_local_id") val replacesLocalId: String? = null,
    val deleted: Boolean? = null,
    val favorite: Boolean? = null,
    val albums: List<String>? = null,
    /** Bucket ids parallel to [albums]. */
    @SerialName("album_ids") val albumIds: List<String>? = null,
    /** `false`: the phone reverted the edit, render the original again. */
    val edited: Boolean? = null,
)

@Serializable
data class SyncAssetsRequest(
    val cursor: String? = null,
    val assets: List<AssetDelta>,
)

/**
 * One `/sync/assets` result. [outcome] is kept as a string: an outcome this client does not
 * know leaves the item pending (PROTOCOL.md §7.2). [mediaId] is present only for items
 * this device created; [reason] only with outcome `rejected`.
 */
@Serializable
data class AssetResult(
    @SerialName("local_id") val localId: String,
    val outcome: String,
    @SerialName("media_id") val mediaId: Long? = null,
    val reason: String? = null,
)

/** Values of [AssetResult.outcome] and [AssetResult.reason]. */
object SyncOutcomes {
    const val APPLIED = "applied"
    const val UNCHANGED = "unchanged"
    const val NOT_LINKED = "not_linked"
    const val IGNORED = "ignored"
    const val REJECTED = "rejected"

    const val REASON_NOT_OWNER = "not_owner"
    const val REASON_DELETE_CAP_EXCEEDED = "delete_cap_exceeded"
    const val REASON_INVALID = "invalid"
    const val REASON_REKEY_CONFLICT = "rekey_conflict"
}

/** [cursor] is the cursor the server has stored after the call (it may differ from the one sent). */
@Serializable
data class SyncAssetsResponse(
    val results: List<AssetResult>,
    val cursor: String? = null,
)

@Serializable
data class ErrorBody(
    val code: String,
    val message: String = "",
    val details: JsonElement? = null,
)

@Serializable
data class ErrorEnvelope(val error: ErrorBody)
