package bzh.v.cleanroom

import android.app.Activity
import android.content.Context
import android.content.Intent
import android.net.Uri
import android.os.Build
import android.os.Bundle
import android.provider.OpenableColumns
import android.util.Log
import android.widget.Toast
import androidx.work.BackoffPolicy
import androidx.work.Constraints
import androidx.work.CoroutineWorker
import androidx.work.NetworkType
import androidx.work.OneTimeWorkRequestBuilder
import androidx.work.WorkManager
import androidx.work.WorkerParameters
import androidx.work.workDataOf
import java.io.File
import java.util.concurrent.TimeUnit

/**
 * "Share → Cleanroom" from any app: the photos and videos shared are copied into the app's cache (the right to read
 * them ends with this activity), then [ShareWorker] sends them to the library and removes the copies.
 */
class ShareActivity : Activity() {
    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        if (Account.current == null) {
            Toast.makeText(this, "Pair Cleanroom with your server first", Toast.LENGTH_LONG).show()
            finish()
            return
        }
        val uris = shared(intent)
        val folder = File(cacheDir, "share").apply { mkdirs() }
        val copied = uris.mapIndexedNotNull { index, uri ->
            runCatching {
                val name = displayName(uri) ?: "shared-$index"
                // A prefix of our own keeps two shared files of the same name apart; the server keeps the name.
                val file = File(folder, "${System.currentTimeMillis()}-$index-${name.replace('/', '_')}")
                contentResolver.openInputStream(uri)!!.use { input -> file.outputStream().use { input.copyTo(it) } }
                file.path
            }.onFailure { Log.w("Cleanroom", "Could not read $uri", it) }.getOrNull()
        }
        if (copied.isEmpty()) {
            Toast.makeText(this, "Nothing Cleanroom can keep was shared", Toast.LENGTH_LONG).show()
        } else {
            ShareWorker.enqueue(this, copied)
            val what = if (copied.size == 1) "1 item" else "${copied.size} items"
            Toast.makeText(this, "Sending $what to your library", Toast.LENGTH_SHORT).show()
        }
        finish()
    }

    private fun shared(intent: Intent): List<Uri> = when (intent.action) {
        Intent.ACTION_SEND -> listOfNotNull(
            if (Build.VERSION.SDK_INT >= 33) intent.getParcelableExtra(Intent.EXTRA_STREAM, Uri::class.java)
            else @Suppress("DEPRECATION") intent.getParcelableExtra(Intent.EXTRA_STREAM)
        )
        Intent.ACTION_SEND_MULTIPLE ->
            (if (Build.VERSION.SDK_INT >= 33) intent.getParcelableArrayListExtra(Intent.EXTRA_STREAM, Uri::class.java)
             else @Suppress("DEPRECATION") intent.getParcelableArrayListExtra(Intent.EXTRA_STREAM)).orEmpty()
        else -> emptyList()
    }

    private fun displayName(uri: Uri): String? =
        contentResolver.query(uri, arrayOf(OpenableColumns.DISPLAY_NAME), null, null, null)?.use { cursor ->
            if (cursor.moveToFirst()) cursor.getString(0) else null
        }
}

/** Sends shared files (copies in the cache) to the library, then removes them. */
class ShareWorker(context: Context, params: WorkerParameters) : CoroutineWorker(context, params) {
    override suspend fun doWork(): Result {
        if (Account.current == null) return Result.failure()
        val files = inputData.getStringArray(FILES).orEmpty().map(::File).filter { it.isFile }
        var failed = 0
        for (file in files) {
            if (isStopped) return Result.retry()
            try {
                val name = file.name.split('-', limit = 3).getOrElse(2) { file.name }
                val modified = file.lastModified() / 1000
                android.os.ParcelFileDescriptor.open(file, android.os.ParcelFileDescriptor.MODE_READ_ONLY).use { fd ->
                    val sha = unwrap(Native.sha256(fd.fd)) as String
                    if (unwrap(Native.uploadState(sha)) as String == "missing") {
                        android.os.ParcelFileDescriptor.open(file, android.os.ParcelFileDescriptor.MODE_READ_ONLY).use {
                            unwrap(Native.upload(it.fd, sha, name, modified))
                        }
                    }
                }
                file.delete()
            } catch (e: Exception) {
                failed++
                Log.w("Cleanroom", "Sending ${file.name} failed", e)
            }
        }
        if (failed == 0) return Result.success()
        // What failed stays and is tried again (the server may be out of reach), for about two days at most.
        if (runAttemptCount < MAX_ATTEMPTS) return Result.retry()
        files.forEach { it.delete() }
        return Result.failure()
    }

    companion object {
        private const val FILES = "files"
        private const val MAX_ATTEMPTS = 20

        fun enqueue(context: Context, files: List<String>) {
            val request = OneTimeWorkRequestBuilder<ShareWorker>()
                .setInputData(workDataOf(FILES to files.toTypedArray()))
                .setConstraints(Constraints.Builder().setRequiredNetworkType(NetworkType.CONNECTED).build())
                .setBackoffCriteria(BackoffPolicy.EXPONENTIAL, 30, TimeUnit.SECONDS)
                .build()
            WorkManager.getInstance(context).enqueue(request)
        }
    }
}
