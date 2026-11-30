package dev.lancem.peegel.sync

import android.content.ClipData
import android.content.Context
import android.database.Cursor
import android.graphics.Bitmap
import android.graphics.BitmapFactory
import android.net.Uri
import android.provider.OpenableColumns
import androidx.core.content.FileProvider
import java.io.ByteArrayOutputStream
import java.io.File

/** Reading clipboard / shared content, and storing files so other apps can paste them. */
object ClipFiles {
    const val PNG_MIME = "image/png"
    const val JPEG_MIME = "image/jpeg"
    const val MIME_OCTET_STREAM = "application/octet-stream"
    const val MAX_IMAGE_BYTES = 20 * 1024 * 1024
    const val MAX_FILE_BYTES = 20 * 1024 * 1024
    private const val KEEP_FILES = 30

    data class Content(val mime: String, val body: ByteArray, val name: String? = null)

    fun isImage(mime: String) = mime == PNG_MIME || mime == JPEG_MIME

    /** Any non-image file; `name` distinguishes a `.txt` file from a plain-text clip. */
    fun isDocument(mime: String, name: String? = null): Boolean =
        !isImage(mime) && (mime != Protocol.TEXT_MIME || name != null)

    private fun dir(context: Context) = File(context.cacheDir, "clips").apply { mkdirs() }

    fun fileFor(context: Context, sha: String, mime: String, name: String? = null): File {
        val dir = dir(context)
        if (isImage(mime)) {
            return File(dir, "$sha.${if (mime == JPEG_MIME) "jpg" else "png"}")
        }
        val extension = extensionFor(name, mime)
        val safeName = safeName(name ?: "$sha.$extension", "clip.$extension")
        return File(File(dir, sha), safeName)
    }

    /** Saves bytes named by hash and prunes old files. */
    fun store(context: Context, sha: String, mime: String, body: ByteArray, name: String? = null): File {
        val file = fileFor(context, sha, mime, name)
        file.parentFile?.mkdirs()
        if (!file.exists()) file.writeBytes(body)
        file.setLastModified(System.currentTimeMillis())
        dir(context).listFiles()
            ?.sortedByDescending { it.lastModified() }
            ?.drop(KEEP_FILES)
            ?.forEach { it.deleteRecursively() }
        return file
    }

    fun uriFor(context: Context, file: File): Uri =
        FileProvider.getUriForFile(context, "${context.packageName}.clips", file)

    fun fileClip(context: Context, file: File): ClipData =
        ClipData.newUri(context.contentResolver, "Peegel file", uriFor(context, file))

    fun imageClip(context: Context, file: File): ClipData = fileClip(context, file)

    /** Reads the first item of a clip: a file if it points to one, otherwise its text. */
    fun read(context: Context, clip: ClipData?): Content? {
        val item = clip?.takeIf { it.itemCount > 0 }?.getItemAt(0) ?: return null
        item.uri?.let { uri -> readUri(context, uri)?.let { return it } }
        val text = item.coerceToText(context)?.toString()
        return if (text.isNullOrEmpty()) null else Content(Protocol.TEXT_MIME, text.toByteArray())
    }

    /** Reads any shared URI as raw file bytes, converting non-PNG/JPEG images to PNG. */
    fun readUri(context: Context, uri: Uri, name: String? = null): Content? {
        val type = context.contentResolver.getType(uri) ?: MIME_OCTET_STREAM
        val bytes = readBytes(context, uri, MAX_FILE_BYTES) ?: return null
        if (bytes.isEmpty()) return null
        val displayName = name ?: queryDisplayName(context, uri) ?: uri.lastPathSegment
        return when {
            type == PNG_MIME || type == JPEG_MIME -> Content(type, bytes, displayName)
            type.startsWith("image/") -> {
                val bitmap = BitmapFactory.decodeByteArray(bytes, 0, bytes.size) ?: return null
                val png = ByteArrayOutputStream()
                    .also { bitmap.compress(Bitmap.CompressFormat.PNG, 100, it) }
                    .toByteArray()
                if (png.size <= MAX_IMAGE_BYTES) Content(PNG_MIME, png, displayName) else null
            }
            else -> Content(type.ifBlank { MIME_OCTET_STREAM }, bytes, displayName)
        }
    }

    /** Reads an image URI as PNG or JPEG, converting other formats (WebP, HEIC…) to PNG. */
    fun readImage(context: Context, uri: Uri): Content? {
        val content = readUri(context, uri) ?: return null
        return if (content.mime.startsWith("image/")) content else null
    }

    private fun readBytes(context: Context, uri: Uri, maxBytes: Int): ByteArray? {
        val stream = context.contentResolver.openInputStream(uri) ?: return null
        stream.use { input ->
            val buffer = ByteArrayOutputStream()
            val chunk = ByteArray(64 * 1024)
            while (true) {
                val n = input.read(chunk)
                if (n < 0) break
                buffer.write(chunk, 0, n)
                if (buffer.size() > maxBytes) return null
            }
            return buffer.toByteArray()
        }
    }

    private fun queryDisplayName(context: Context, uri: Uri): String? {
        val cursor: Cursor = context.contentResolver.query(uri, arrayOf(OpenableColumns.DISPLAY_NAME), null, null, null)
            ?: return null
        cursor.use {
            if (!it.moveToFirst()) return null
            val index = it.getColumnIndex(OpenableColumns.DISPLAY_NAME)
            return if (index >= 0 && !it.isNull(index)) it.getString(index) else null
        }
    }

    private fun safeName(name: String, fallback: String): String {
        val base = name.substringAfterLast('/').substringAfterLast('\\').trim()
        val sanitized = base.replace(Regex("[^a-zA-Z0-9._-]"), "_").trim('.')
        return sanitized.ifEmpty { fallback }
    }

    private fun extensionFor(name: String?, mime: String): String {
        val fromName = name
            ?.let { if (it.contains('.')) it.substringAfterLast('.') else null }
            ?.takeIf { it.isNotBlank() && it.length <= 8 }
        return fromName ?: when (mime) {
            PNG_MIME -> "png"
            JPEG_MIME -> "jpg"
            "application/pdf" -> "pdf"
            else -> "bin"
        }
    }

    /** Decodes a small preview for the history list. */
    fun thumbnail(path: String, maxSize: Int = 320): Bitmap? {
        val bounds = BitmapFactory.Options().apply { inJustDecodeBounds = true }
        BitmapFactory.decodeFile(path, bounds)
        if (bounds.outWidth <= 0) return null
        var sample = 1
        while (bounds.outWidth / (sample * 2) >= maxSize && bounds.outHeight / (sample * 2) >= maxSize) sample *= 2
        return BitmapFactory.decodeFile(path, BitmapFactory.Options().apply { inSampleSize = sample })
    }
}
