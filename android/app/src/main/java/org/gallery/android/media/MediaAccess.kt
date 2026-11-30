package org.gallery.android.media

import android.Manifest
import android.content.Context
import android.content.pm.PackageManager
import android.os.Build
import androidx.core.content.ContextCompat

/** How much of the media library the app can see. */
enum class MediaAccess {
    /** All photos and videos. */
    FULL,

    /** Android 14+ "selected photos": only items the user picked; new photos stay invisible. */
    PARTIAL,

    /** Nothing. */
    NONE,
}

data class MediaPermissions(
    val access: MediaAccess,
    val images: Boolean,
    val videos: Boolean,
    /** `ACCESS_MEDIA_LOCATION` (API 29+): without it MediaStore redacts GPS EXIF. */
    val location: Boolean,
) {
    companion object {
        fun of(context: Context): MediaPermissions {
            fun granted(p: String) = ContextCompat.checkSelfPermission(context, p) == PackageManager.PERMISSION_GRANTED
            val location = Build.VERSION.SDK_INT < Build.VERSION_CODES.Q || granted(Manifest.permission.ACCESS_MEDIA_LOCATION)
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
                val images = granted(Manifest.permission.READ_MEDIA_IMAGES)
                val videos = granted(Manifest.permission.READ_MEDIA_VIDEO)
                if (images || videos) return MediaPermissions(MediaAccess.FULL, images, videos, location)
                if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.UPSIDE_DOWN_CAKE &&
                    granted(Manifest.permission.READ_MEDIA_VISUAL_USER_SELECTED)
                ) {
                    return MediaPermissions(MediaAccess.PARTIAL, images = true, videos = true, location = location)
                }
                return MediaPermissions(MediaAccess.NONE, images = false, videos = false, location = location)
            }
            val read = granted(Manifest.permission.READ_EXTERNAL_STORAGE)
            return MediaPermissions(if (read) MediaAccess.FULL else MediaAccess.NONE, read, read, location)
        }

        /** Runtime permissions to request for full media access on this API level. */
        fun requestList(): Array<String> = when {
            Build.VERSION.SDK_INT >= Build.VERSION_CODES.UPSIDE_DOWN_CAKE -> arrayOf(
                Manifest.permission.READ_MEDIA_IMAGES,
                Manifest.permission.READ_MEDIA_VIDEO,
                Manifest.permission.READ_MEDIA_VISUAL_USER_SELECTED,
            )
            Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU -> arrayOf(
                Manifest.permission.READ_MEDIA_IMAGES,
                Manifest.permission.READ_MEDIA_VIDEO,
            )
            else -> arrayOf(Manifest.permission.READ_EXTERNAL_STORAGE)
        }
    }
}
