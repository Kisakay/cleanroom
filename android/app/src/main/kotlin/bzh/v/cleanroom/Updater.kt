package bzh.v.cleanroom

import android.app.PendingIntent
import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.content.pm.PackageInstaller
import android.os.Build
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.withContext
import org.json.JSONObject
import java.security.MessageDigest

/** A newer app published by the server (`GET /api/v1/apps/android`). */
data class Release(val versionCode: Long, val versionName: String, val size: Long, val sha256: String)

/** Updates the app from the server it backs up to, without a cable or a store. */
object Updater {
    /** The published release when it is newer than this app, or null. */
    suspend fun available(context: Context): Release? {
        val json = runCatching { Api.get("/api/v1/apps/android") as JSONObject }.getOrNull() ?: return null
        val release = Release(json.optLong("version_code"), json.optString("version_name"), json.optLong("size"),
                              json.optString("sha256"))
        val installed = context.packageManager.getPackageInfo(context.packageName, 0).longVersionCode
        return release.takeIf { it.versionCode > installed }
    }

    /**
     * Downloads the APK, checks its SHA-256 against the one announced, and hands it to Android, which asks the user
     * to confirm. Android refuses an APK signed with another key, so a server cannot slip in someone else's app.
     */
    suspend fun install(context: Context, release: Release) {
        val apk = withContext(Dispatchers.IO) { Native.bytes("/api/v1/apps/android/apk") }
            ?: throw ServerError("The update could not be downloaded")
        val sha = MessageDigest.getInstance("SHA-256").digest(apk).joinToString("") { "%02x".format(it) }
        if (sha != release.sha256) throw ServerError("The update was damaged on the way: try again")
        withContext(Dispatchers.IO) {
            val installer = context.packageManager.packageInstaller
            val params = PackageInstaller.SessionParams(PackageInstaller.SessionParams.MODE_FULL_INSTALL).apply {
                setAppPackageName(context.packageName)
                if (Build.VERSION.SDK_INT >= 31) setRequireUserAction(PackageInstaller.SessionParams.USER_ACTION_NOT_REQUIRED)
            }
            val id = installer.createSession(params)
            installer.openSession(id).use { session ->
                session.openWrite("cleanroom.apk", 0, apk.size.toLong()).use { it.write(apk); session.fsync(it) }
                val intent = Intent(context, UpdateReceiver::class.java)
                val flags = PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_MUTABLE
                session.commit(PendingIntent.getBroadcast(context, id, intent, flags).intentSender)
            }
        }
    }
}

/** Android's answer about an update: it may first need the user to confirm. */
class UpdateReceiver : BroadcastReceiver() {
    override fun onReceive(context: Context, intent: Intent) {
        if (intent.getIntExtra(PackageInstaller.EXTRA_STATUS, -1) == PackageInstaller.STATUS_PENDING_USER_ACTION) {
            @Suppress("DEPRECATION")
            val confirm = (if (Build.VERSION.SDK_INT >= 33) intent.getParcelableExtra(Intent.EXTRA_INTENT, Intent::class.java)
                           else intent.getParcelableExtra(Intent.EXTRA_INTENT)) ?: return
            context.startActivity(confirm.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK))
        }
    }
}
