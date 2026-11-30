package org.gallery.android.core.pairing

import java.net.URI
import java.net.URISyntaxException
import java.net.URLDecoder
import java.util.Locale

/** Thrown for anything that is not an acceptable server origin or pairing payload. */
class PairingFormatException(message: String) : IllegalArgumentException(message)

/**
 * A normalised server origin `https://host[:port]` (PROTOCOL.md §0 "Origin"):
 * lower-case scheme and host, default port removed, no path, query, fragment or
 * user info. Plain `http` is only accepted when [allowHttp] (unit tests); the app
 * itself disables cleartext traffic.
 */
@JvmInline
value class ServerOrigin private constructor(val value: String) {
    /** Absolute URL of an API route, e.g. `apiUrl("/uploads/check")`. */
    fun apiUrl(path: String): String {
        require(path.startsWith("/")) { "path must start with /" }
        return "$value$API_PREFIX$path"
    }

    override fun toString(): String = value

    companion object {
        const val API_PREFIX = "/api/v1"

        fun parse(text: String, allowHttp: Boolean = false): ServerOrigin {
            val uri = try {
                URI(text.trim())
            } catch (e: URISyntaxException) {
                throw PairingFormatException("server is not a URL")
            }
            val scheme = uri.scheme?.lowercase(Locale.ROOT)
                ?: throw PairingFormatException("server URL has no scheme")
            if (scheme != "https" && !(allowHttp && scheme == "http")) {
                throw PairingFormatException("server URL must use https")
            }
            if (uri.rawUserInfo != null) throw PairingFormatException("server URL must not contain user info")
            val host = uri.host?.lowercase(Locale.ROOT)
            if (host.isNullOrEmpty()) throw PairingFormatException("server URL has no host")
            val path = uri.rawPath.orEmpty()
            if (path.isNotEmpty() && path != "/") throw PairingFormatException("server URL must be an origin without a path")
            if (uri.rawQuery != null || uri.rawFragment != null) {
                throw PairingFormatException("server URL must not have a query or fragment")
            }
            val port = uri.port
            val defaultPort = if (scheme == "https") 443 else 80
            val authority = if (port == -1 || port == defaultPort) host else "$host:$port"
            return ServerOrigin("$scheme://$authority")
        }
    }
}

/** Parsed `gallery-pair:v1?server=<origin>&code=<code>` (PROTOCOL.md §3.1). */
data class PairingPayload(val server: ServerOrigin, val code: String) {
    companion object {
        const val SCHEME = "gallery-pair"
        const val VERSION = "v1"
        // §3.1 says base32 (A–Z, 2–7), but its own example code contains 8 and 9; accept
        // A–Z and 0–9 so the documented form is not rejected (the server decides).
        private val CODE_RE = Regex("^[A-Z0-9]{26}$")

        /** Upper-cases and strips spaces and `-` (manual entry rule), then validates. */
        fun normalizeCode(raw: String): String {
            val code = raw.uppercase(Locale.ROOT).filterNot { it == ' ' || it == '-' || it == '\t' }
            if (!CODE_RE.matches(code)) {
                throw PairingFormatException("pairing code must be 26 letters or digits")
            }
            return code
        }

        fun parse(text: String, allowHttp: Boolean = false): PairingPayload {
            val trimmed = text.trim()
            val colon = trimmed.indexOf(':')
            if (colon <= 0 || trimmed.substring(0, colon).lowercase(Locale.ROOT) != SCHEME) {
                throw PairingFormatException("not a gallery pairing code")
            }
            val rest = trimmed.substring(colon + 1)
            val q = rest.indexOf('?')
            val version = if (q < 0) rest else rest.substring(0, q)
            if (version != VERSION) throw PairingFormatException("unsupported pairing version '$version'")
            if (q < 0) throw PairingFormatException("pairing payload has no parameters")
            val params = HashMap<String, String>()
            for (part in rest.substring(q + 1).split('&')) {
                if (part.isEmpty()) continue
                val eq = part.indexOf('=')
                if (eq <= 0) throw PairingFormatException("malformed pairing parameter")
                val name = part.substring(0, eq)
                val value = try {
                    URLDecoder.decode(part.substring(eq + 1), "UTF-8")
                } catch (e: IllegalArgumentException) {
                    throw PairingFormatException("malformed percent-encoding")
                }
                if (params.put(name, value) != null) throw PairingFormatException("duplicate parameter '$name'")
            }
            val server = params["server"] ?: throw PairingFormatException("pairing payload has no server")
            val code = params["code"] ?: throw PairingFormatException("pairing payload has no code")
            return PairingPayload(ServerOrigin.parse(server, allowHttp), normalizeCode(code))
        }
    }
}
