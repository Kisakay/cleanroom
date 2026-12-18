package bzh.v.cleanroom

import android.graphics.BitmapFactory
import android.util.LruCache
import androidx.compose.ui.graphics.ImageBitmap
import androidx.compose.ui.graphics.asImageBitmap
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.sync.Semaphore
import kotlinx.coroutines.sync.withPermit
import kotlinx.coroutines.withContext

/**
 * Thumbnails and previews from the server, kept in memory and on disk (the app's cache, at most 300 MB, the
 * least recently shown removed first): scrolling back, or opening the app again, costs no data.
 */
object Images {
    private const val DISK_MAX = 300L * 1024 * 1024
    private const val DISK_AFTER_PRUNE = 250L * 1024 * 1024
    private val cache = object : LruCache<String, ImageBitmap>(96 * 1024 * 1024) {
        override fun sizeOf(key: String, value: ImageBitmap) = value.width * value.height * 4
    }
    private val fetches = Semaphore(6)
    private var dir: java.io.File? = null

    fun init(context: android.content.Context) {
        dir = java.io.File(context.cacheDir, "pictures").apply { mkdirs() }
        Thread { prune() }.start()
    }

    fun cached(path: String): ImageBitmap? = cache.get(path)

    private fun fileOf(path: String): java.io.File? {
        val folder = dir ?: return null
        val name = java.security.MessageDigest.getInstance("SHA-256").digest(path.toByteArray())
            .joinToString("") { "%02x".format(it) }
        return java.io.File(folder, name)
    }

    suspend fun load(path: String): ImageBitmap? {
        cache.get(path)?.let { return it }
        return fetches.withPermit {
            withContext(Dispatchers.IO) {
                val file = fileOf(path)
                val bytes = file?.takeIf { it.isFile }?.let { kept ->
                    kept.setLastModified(System.currentTimeMillis())
                    runCatching { kept.readBytes() }.getOrNull()
                } ?: Native.bytes(path)?.also { fetched ->
                    if (file != null) runCatching {
                        val partial = java.io.File(file.path + ".part")
                        partial.writeBytes(fetched)
                        partial.renameTo(file)
                    }
                } ?: return@withContext null
                BitmapFactory.decodeByteArray(bytes, 0, bytes.size)?.asImageBitmap()
            }
        }?.also { cache.put(path, it) }
    }

    /** Keeps the disk cache under its size, removing the pictures shown least recently. */
    private fun prune() {
        val files = dir?.listFiles()?.filter { it.isFile } ?: return
        var total = files.sumOf { it.length() }
        if (total <= DISK_MAX) return
        for (file in files.sortedBy { it.lastModified() }) {
            if (total <= DISK_AFTER_PRUNE) break
            total -= file.length()
            file.delete()
        }
    }

    /** Forgets every picture (another server, or unpairing). */
    fun clear() {
        cache.evictAll()
        dir?.listFiles()?.forEach { it.delete() }
    }
}
