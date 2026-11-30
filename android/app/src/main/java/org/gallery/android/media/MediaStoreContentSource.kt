package org.gallery.android.media

import android.content.ContentUris
import android.content.Context
import android.os.Build
import android.os.ParcelFileDescriptor
import android.provider.MediaStore
import org.gallery.android.core.upload.ContentChangedException
import org.gallery.android.core.upload.ContentSource
import org.gallery.android.data.AssetEntity
import java.io.FileNotFoundException
import java.io.IOException
import java.io.InputStream

/**
 * Opens MediaStore items for hashing and upload. With `ACCESS_MEDIA_LOCATION` granted
 * the URI goes through [MediaStore.setRequireOriginal], so the bytes include the GPS
 * EXIF / video location that MediaStore otherwise redacts; hash and upload always use
 * the same form, and a permission change in between surfaces as a hash mismatch, after
 * which the item is re-hashed.
 */
class MediaStoreContentSource(private val context: Context) : ContentSource {
    override fun open(asset: AssetEntity, offset: Long): InputStream {
        val uri = ContentUris.withAppendedId(MediaScanner.collection(asset.volume, asset.isVideo), asset.localId)
        val resolver = context.contentResolver
        val pfd = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q && MediaPermissions.of(context).location) {
            try {
                resolver.openFileDescriptor(MediaStore.setRequireOriginal(uri), "r")
            } catch (_: UnsupportedOperationException) {
                // The provider refuses the original for this item: use the (possibly
                // location-redacted) form, deterministically for hash and upload alike.
                resolver.openFileDescriptor(uri, "r")
            }
        } else {
            resolver.openFileDescriptor(uri, "r")
        } ?: throw FileNotFoundException("no descriptor for item ${asset.localId}")
        val stream = ParcelFileDescriptor.AutoCloseInputStream(pfd)
        if (offset > 0) {
            try {
                try {
                    stream.channel.position(offset)
                } catch (_: IOException) {
                    skipFully(stream, offset) // not seekable (pipe-backed provider)
                }
            } catch (e: IOException) {
                stream.close()
                throw e
            }
        }
        return stream
    }

    private fun skipFully(input: InputStream, count: Long) {
        var left = count
        val buf = ByteArray(64 * 1024)
        while (left > 0) {
            val n = input.read(buf, 0, minOf(buf.size.toLong(), left).toInt())
            if (n < 0) throw ContentChangedException("file is shorter than the upload offset")
            left -= n
        }
    }
}
