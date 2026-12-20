package bzh.v.cleanroom

import android.content.ContentUris
import android.content.ContentValues
import android.content.Context
import android.database.sqlite.SQLiteDatabase
import android.database.sqlite.SQLiteOpenHelper
import android.net.Uri
import android.provider.MediaStore
import android.util.Log
import androidx.work.BackoffPolicy
import androidx.work.Constraints
import androidx.work.CoroutineWorker
import androidx.work.ExistingPeriodicWorkPolicy
import androidx.work.ExistingWorkPolicy
import androidx.work.NetworkType
import androidx.work.OneTimeWorkRequestBuilder
import androidx.work.PeriodicWorkRequestBuilder
import androidx.work.WorkManager
import androidx.work.WorkerParameters
import androidx.work.workDataOf
import java.util.concurrent.TimeUnit

/** A photo or video of the phone. */
data class LocalMedia(val uri: Uri, val name: String, val size: Long, val modified: Long, val video: Boolean) {
    /** Changes whenever the file does, so a changed file is hashed again. */
    val key get() = "$uri|$size|$modified"
}

object Phone {
    /** Every photo and video MediaStore knows, newest first. */
    fun media(context: Context): List<LocalMedia> {
        val out = mutableListOf<LocalMedia>()
        for ((collection, video) in listOf(
            MediaStore.Images.Media.getContentUri(MediaStore.VOLUME_EXTERNAL) to false,
            MediaStore.Video.Media.getContentUri(MediaStore.VOLUME_EXTERNAL) to true,
        )) {
            val columns = arrayOf(MediaStore.MediaColumns._ID, MediaStore.MediaColumns.DISPLAY_NAME,
                                  MediaStore.MediaColumns.SIZE, MediaStore.MediaColumns.DATE_MODIFIED)
            // Copies saved from the library (Downloads.kt) are left out: they are there already.
            val saved = "${MediaStore.MediaColumns.RELATIVE_PATH} IS NULL OR " +
                "(${MediaStore.MediaColumns.RELATIVE_PATH} NOT LIKE ? AND ${MediaStore.MediaColumns.RELATIVE_PATH} NOT LIKE ?)"
            val folders = arrayOf("Pictures/${Downloads.FOLDER}/%", "Movies/${Downloads.FOLDER}/%")
            context.contentResolver.query(collection, columns, saved, folders,
                                          "${MediaStore.MediaColumns.DATE_MODIFIED} DESC")?.use { cursor ->
                while (cursor.moveToNext()) {
                    val uri = ContentUris.withAppendedId(collection, cursor.getLong(0))
                    out += LocalMedia(uri, cursor.getString(1) ?: "media", cursor.getLong(2), cursor.getLong(3) * 1000, video)
                }
            }
        }
        return out.sortedByDescending { it.modified }
    }

    /** The file as stored, GPS position included (needs ACCESS_MEDIA_LOCATION). */
    fun original(item: LocalMedia): Uri =
        if (item.video) item.uri else runCatching { MediaStore.setRequireOriginal(item.uri) }.getOrDefault(item.uri)
}

/** What the phone knows of each file: its SHA-256 and where it stands on the server. */
class BackupDb(context: Context) : SQLiteOpenHelper(context, "backup.db", null, 1) {
    override fun onCreate(db: SQLiteDatabase) {
        db.execSQL("CREATE TABLE files (key TEXT PRIMARY KEY, uri TEXT NOT NULL, sha TEXT NOT NULL, state TEXT NOT NULL)")
    }

    override fun onUpgrade(db: SQLiteDatabase, old: Int, new: Int) {}

    fun get(key: String): Pair<String, String>? = readableDatabase.rawQuery(
        "SELECT sha, state FROM files WHERE key = ?", arrayOf(key)
    ).use { if (it.moveToFirst()) it.getString(0) to it.getString(1) else null }

    fun put(item: LocalMedia, sha: String, state: String) {
        writableDatabase.insertWithOnConflict("files", null, ContentValues().apply {
            put("key", item.key); put("uri", item.uri.toString()); put("sha", sha); put("state", state)
        }, SQLiteDatabase.CONFLICT_REPLACE)
    }

    fun counts(): Map<String, Int> = readableDatabase.rawQuery("SELECT state, COUNT(*) FROM files GROUP BY state", null)
        .use { c -> buildMap { while (c.moveToNext()) put(c.getString(0), c.getInt(1)) } }

    /** Files the server reported as stored: (uri, sha). */
    fun stored(): List<Pair<Uri, String>> = readableDatabase.rawQuery(
        "SELECT uri, sha FROM files WHERE state = 'stored'", null
    ).use { c -> buildList { while (c.moveToNext()) add(Uri.parse(c.getString(0)) to c.getString(1)) } }

    /** Where each phone file stands, by URI: stored, pending, rejected or missing. */
    fun states(): Map<String, String> = readableDatabase.rawQuery("SELECT uri, state FROM files", null)
        .use { c -> buildMap { while (c.moveToNext()) put(c.getString(0), c.getString(1)) } }

    /** Files sent or filed: (uri, sha), to ask the server where they stand now. */
    fun sent(): List<Pair<Uri, String>> = readableDatabase.rawQuery(
        "SELECT uri, sha FROM files WHERE state IN ('stored', 'pending')", null
    ).use { c -> buildList { while (c.moveToNext()) add(Uri.parse(c.getString(0)) to c.getString(1)) } }

    fun setState(uri: Uri, state: String) {
        writableDatabase.update("files", ContentValues().apply { put("state", state) }, "uri = ?", arrayOf(uri.toString()))
    }

    fun forget(uri: Uri) {
        writableDatabase.delete("files", "uri = ?", arrayOf(uri.toString()))
    }
}

/** Sends the phone's photos and videos the server does not have. */
class BackupWorker(context: Context, params: WorkerParameters) : CoroutineWorker(context, params) {
    override suspend fun doWork(): Result {
        if (Account.current == null) return Result.success()
        val db = BackupDb(applicationContext)
        // A chosen set of photos (moving them to the library), or all of them.
        val chosen = inputData.getStringArray(ONLY)?.toSet()
        val items = Phone.media(applicationContext).filter { chosen == null || it.uri.toString() in chosen }
        var sent = 0
        var failed = 0
        var lastError: String? = null
        // Something to send: run as a foreground service with a notice, so Android does not stop a long backup
        // (videos) after ten minutes.
        val toSend = items.count { db.get(it.key)?.second != "stored" }
        if (toSend > 0) foreground(0, toSend)
        var handled = 0
        for ((index, item) in items.withIndex()) {
            if (isStopped) break
            setProgress(workDataOf("done" to index, "total" to items.size, "sent" to sent))
            try {
                val known = db.get(item.key)
                if (known?.second == "stored") continue
                if (++handled % 5 == 0) foreground(handled, toSend)
                val sha = known?.first ?: hash(item) ?: continue
                var state = unwrap(Native.uploadState(sha)) as String
                if (state == "missing") {
                    state = send(item, sha) ?: continue
                    sent++
                }
                db.put(item, sha, state)
            } catch (e: Exception) {
                failed++
                lastError = "${item.name}: ${e.message ?: e.javaClass.simpleName}"
                Log.w("Cleanroom", "Backup of ${item.uri} failed", e)
                if (e is ServerError && e.message?.contains("cannot reach") == true) {
                    remember(applicationContext, lastError)
                    BackupNotice.failed(applicationContext, lastError)
                    return Result.retry()
                }
            }
        }
        setProgress(workDataOf("done" to items.size, "total" to items.size, "sent" to sent))
        waitUntilFiled(db, items)
        // Watching for new photos: arm the next watch, after this run (APPEND: replacing would cancel this run).
        if (inputData.getBoolean(WATCHING, false)) watch(applicationContext, ExistingWorkPolicy.APPEND_OR_REPLACE)
        remember(applicationContext, if (failed > 0) "$failed failed. Last: $lastError" else null)
        if (failed > 0) BackupNotice.failed(applicationContext, "$failed failed. Last: $lastError")
        else BackupNotice.succeeded(applicationContext, sent)
        return if (failed > 0) Result.retry() else Result.success(workDataOf("sent" to sent))
    }

    private suspend fun foreground(done: Int, total: Int) {
        // Refused when Android started this run while the app was in the background (Android 12+): the backup
        // then goes on as ordinary background work.
        runCatching { setForeground(BackupNotice.info(applicationContext, done, total)) }
            .onFailure { Log.i("Cleanroom", "Backing up without a foreground notice: ${it.message}") }
    }

    /** Files just sent are `pending` until the server's import files them: asks again for up to five minutes. */
    private suspend fun waitUntilFiled(db: BackupDb, items: List<LocalMedia>) {
        repeat(30) {
            val pending = items.mapNotNull { item -> db.get(item.key)?.takeIf { it.second == "pending" }?.let { item to it.first } }
            if (pending.isEmpty() || isStopped) return
            setProgress(workDataOf("filing" to pending.size))
            for ((item, sha) in pending) {
                val state = runCatching { unwrap(Native.uploadState(sha)) as String }.getOrNull() ?: continue
                if (state != "pending") db.put(item, sha, state)
            }
            kotlinx.coroutines.delay(10_000)
        }
    }

    private fun hash(item: LocalMedia): String? =
        applicationContext.contentResolver.openFileDescriptor(Phone.original(item), "r")?.use { fd ->
            unwrap(Native.sha256(fd.fd)) as String
        }

    private fun send(item: LocalMedia, sha: String): String? =
        applicationContext.contentResolver.openFileDescriptor(Phone.original(item), "r")?.use { fd ->
            unwrap(Native.upload(fd.fd, sha, item.name, item.modified)) as String
        }

    companion object {
        /** The last run's problem, shown on the Backup screen (null when it went well). */
        fun lastProblem(context: Context): String? =
            context.getSharedPreferences("backup", Context.MODE_PRIVATE).getString("problem", null)

        private fun remember(context: Context, problem: String?) {
            context.getSharedPreferences("backup", Context.MODE_PRIVATE).edit().putString("problem", problem).apply()
        }

        const val NOW = "backup-now"
        private const val ONLY = "only"

        /** Backs up these photos (or all), then the Backup screen offers to remove what the server has filed. */
        fun move(context: Context, uris: List<Uri>?) {
            context.getSharedPreferences("backup", Context.MODE_PRIVATE).edit()
                .putString("move", uris?.joinToString("\n") { it.toString() } ?: "*").apply()
            val request = OneTimeWorkRequestBuilder<BackupWorker>()
                .setConstraints(Constraints(requiredNetworkType = NetworkType.CONNECTED))
                .setBackoffCriteria(BackoffPolicy.LINEAR, 1, TimeUnit.MINUTES)
                .apply { if (uris != null) setInputData(workDataOf(ONLY to uris.map { it.toString() }.toTypedArray())) }
                .build()
            WorkManager.getInstance(context).enqueueUniqueWork(NOW, ExistingWorkPolicy.REPLACE, request)
        }
        const val AUTOMATIC = "backup-automatic"

        fun now(context: Context, policy: ExistingWorkPolicy = ExistingWorkPolicy.REPLACE) {
            val request = OneTimeWorkRequestBuilder<BackupWorker>()
                .setConstraints(Constraints(requiredNetworkType = NetworkType.CONNECTED))
                // Retried every minute while the server is out of reach (and at once when it is back, see resume).
                .setBackoffCriteria(BackoffPolicy.LINEAR, 1, TimeUnit.MINUTES)
                .build()
            // Replaces a run waiting to retry; the button is disabled while one actually runs.
            WorkManager.getInstance(context).enqueueUniqueWork(NOW, policy, request)
        }

        /** The server is back: a backup that failed for it starts again now, and new photos are watched again. */
        fun resume(context: Context) {
            if (lastProblem(context) != null) now(context, ExistingWorkPolicy.KEEP)
            watch(context, ExistingWorkPolicy.KEEP)
        }

        private const val WATCH = "backup-new-photos"
        private const val WATCHING = "watching"

        private fun prefs(context: Context) = context.getSharedPreferences("backup", Context.MODE_PRIVATE)

        /** Wi-Fi only, unless the user allows mobile data. */
        private fun network(context: Context) =
            if (prefs(context).getBoolean("mobileData", false)) NetworkType.CONNECTED else NetworkType.UNMETERED

        /**
         * Automatic backup: new photos and videos are sent as soon as they appear (see [watch]), and a sweep
         * every 6 hours catches anything missed. `on = false` stops both.
         */
        fun automatic(context: Context, on: Boolean) {
            val manager = WorkManager.getInstance(context)
            if (!on) {
                manager.cancelUniqueWork(AUTOMATIC)
                manager.cancelUniqueWork(WATCH)
                return
            }
            val request = PeriodicWorkRequestBuilder<BackupWorker>(6, TimeUnit.HOURS)
                .setConstraints(Constraints(requiredNetworkType = network(context), requiresBatteryNotLow = true))
                .build()
            // UPDATE: a change of network setting applies to the sweep already scheduled.
            manager.enqueueUniquePeriodicWork(AUTOMATIC, ExistingPeriodicWorkPolicy.UPDATE, request)
            watch(context, ExistingWorkPolicy.REPLACE)
        }

        /**
         * Android runs this when MediaStore gains a photo or video (camera, screenshots, downloads...), 15 seconds
         * after the last change of a burst, so a series of shots is sent together. The run then watches again.
         */
        fun watch(context: Context, policy: ExistingWorkPolicy) {
            if (!prefs(context).getBoolean("automatic", false)) return
            val constraints = Constraints.Builder()
                .setRequiredNetworkType(network(context))
                .addContentUriTrigger(MediaStore.Images.Media.EXTERNAL_CONTENT_URI, true)
                .addContentUriTrigger(MediaStore.Video.Media.EXTERNAL_CONTENT_URI, true)
                .setTriggerContentUpdateDelay(java.time.Duration.ofSeconds(15))
                .setTriggerContentMaxDelay(java.time.Duration.ofMinutes(2))
                .build()
            val request = OneTimeWorkRequestBuilder<BackupWorker>()
                .setConstraints(constraints)
                .setInputData(workDataOf(WATCHING to true))
                .build()
            WorkManager.getInstance(context).enqueueUniqueWork(WATCH, policy, request)
        }
    }
}
