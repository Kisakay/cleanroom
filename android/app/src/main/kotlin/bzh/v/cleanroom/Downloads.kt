package bzh.v.cleanroom

import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.content.ContentValues
import android.content.Context
import android.content.pm.ServiceInfo
import android.provider.MediaStore
import android.util.Log
import androidx.work.CoroutineWorker
import androidx.work.ExistingWorkPolicy
import androidx.work.ForegroundInfo
import androidx.work.OneTimeWorkRequestBuilder
import androidx.work.WorkManager
import androidx.work.WorkerParameters
import androidx.work.workDataOf
import org.json.JSONArray
import org.json.JSONObject
import java.io.File
import java.net.HttpURLConnection
import java.net.URL

/**
 * Copies of library photos and videos kept on the phone, in Pictures/Cleanroom and Movies/Cleanroom, where the
 * phone's gallery shows them and they open without the server. Those folders are left out of the backup (see
 * [Phone.media]): they are already in the library, and freeing space must not remove them.
 */
object Downloads {
    const val FOLDER = "Cleanroom"
    private const val WORK = "downloads"

    /** Queues `items` to be saved on the phone (a file is skipped if one of the same name is already there). */
    fun save(context: Context, items: List<MediaItem>) {
        if (items.isEmpty()) return
        // The list goes in a file: a worker's input is limited to 10 KB.
        val dir = File(context.filesDir, "downloads").apply { mkdirs() }
        val list = JSONArray(items.map { JSONObject().put("path", it.path).put("video", it.isVideo) })
        File(dir, "${System.currentTimeMillis()}-${items.size}.json").writeText(list.toString())
        val request = OneTimeWorkRequestBuilder<DownloadWorker>()
            .setConstraints(androidx.work.Constraints(requiredNetworkType = androidx.work.NetworkType.CONNECTED))
            .build()
        WorkManager.getInstance(context).enqueueUniqueWork(WORK, ExistingWorkPolicy.APPEND_OR_REPLACE, request)
    }
}

/** Saves the queued lists, one file at a time, through the local relay (signed in, certificate checked). */
class DownloadWorker(context: Context, params: WorkerParameters) : CoroutineWorker(context, params) {
    override suspend fun doWork(): Result {
        if (Account.current == null) return Result.failure()
        val lists = File(applicationContext.filesDir, "downloads").listFiles()?.sortedBy { it.name }.orEmpty()
        var failed = 0
        for (list in lists) {
            val items = runCatching { JSONArray(list.readText()) }.getOrNull() ?: run { list.delete(); continue }
            val left = JSONArray()
            for (i in 0 until items.length()) {
                if (isStopped) return Result.retry()
                val entry = items.getJSONObject(i)
                runCatching { foreground(i, items.length()) }
                try {
                    save(entry.getString("path"), entry.optBoolean("video"))
                } catch (e: Exception) {
                    Log.w("Cleanroom", "Saving ${entry.optString("path")} on the phone failed", e)
                    failed++
                    left.put(entry)
                }
            }
            if (left.length() == 0) list.delete() else list.writeText(left.toString())
        }
        return if (failed > 0 && runAttemptCount < 5) Result.retry() else Result.success()
    }

    private fun save(path: String, video: Boolean) {
        val name = path.substringAfterLast('/')
        val folder = (if (video) android.os.Environment.DIRECTORY_MOVIES else android.os.Environment.DIRECTORY_PICTURES) +
            "/" + Downloads.FOLDER + "/"
        val collection = if (video) MediaStore.Video.Media.getContentUri(MediaStore.VOLUME_EXTERNAL_PRIMARY)
                         else MediaStore.Images.Media.getContentUri(MediaStore.VOLUME_EXTERNAL_PRIMARY)
        val resolver = applicationContext.contentResolver
        val exists = resolver.query(collection, arrayOf(MediaStore.MediaColumns._ID),
            "${MediaStore.MediaColumns.RELATIVE_PATH} = ? AND ${MediaStore.MediaColumns.DISPLAY_NAME} = ?",
            arrayOf(folder, name), null)?.use { it.count > 0 } == true
        if (exists) return
        val url = unwrap(Native.relayUrl("/api/v1/media/original?path=${encode(path)}")) as String
        val values = ContentValues().apply {
            put(MediaStore.MediaColumns.DISPLAY_NAME, name)
            put(MediaStore.MediaColumns.MIME_TYPE,
                java.net.URLConnection.guessContentTypeFromName(name) ?: if (video) "video/mp4" else "image/jpeg")
            put(MediaStore.MediaColumns.RELATIVE_PATH, folder)
            put(MediaStore.MediaColumns.IS_PENDING, 1)
        }
        val uri = resolver.insert(collection, values) ?: throw IllegalStateException("MediaStore refused $name")
        try {
            val connection = URL(url).openConnection() as HttpURLConnection
            connection.connectTimeout = 15_000
            connection.readTimeout = 60_000
            if (connection.responseCode != 200) throw IllegalStateException("the server answered ${connection.responseCode}")
            connection.inputStream.use { input ->
                resolver.openOutputStream(uri)!!.use { output -> input.copyTo(output, 1 shl 16) }
            }
            resolver.update(uri, ContentValues().apply { put(MediaStore.MediaColumns.IS_PENDING, 0) }, null, null)
        } catch (e: Exception) {
            resolver.delete(uri, null, null)
            throw e
        }
    }

    private suspend fun foreground(done: Int, total: Int) {
        val manager = applicationContext.getSystemService(NotificationManager::class.java)
        if (manager.getNotificationChannel("downloads") == null) {
            manager.createNotificationChannel(NotificationChannel("downloads", "Saving to the phone",
                NotificationManager.IMPORTANCE_LOW))
        }
        val notification = Notification.Builder(applicationContext, "downloads")
            .setSmallIcon(android.R.drawable.stat_sys_download)
            .setContentTitle("Saving to the phone")
            .setContentText("$done of $total")
            .setProgress(total, done, false)
            .setOngoing(true)
            .build()
        setForeground(ForegroundInfo(9, notification, ServiceInfo.FOREGROUND_SERVICE_TYPE_DATA_SYNC))
    }
}
