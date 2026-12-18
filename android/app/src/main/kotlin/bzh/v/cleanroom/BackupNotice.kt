package bzh.v.cleanroom

import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.content.Context
import android.content.Intent
import android.content.pm.ServiceInfo
import android.app.Notification
import androidx.work.ForegroundInfo

/** Notices about backups: progress while one runs, then its result. */
object BackupNotice {
    private const val CHANNEL = "backup"
    private const val ID = 7
    private const val RESULT = 8
    /** Failed runs in a row before the user is told: one failure is usually a short outage, retried by itself. */
    private const val FAILURES_TO_TELL = 3

    private fun channel(context: Context): NotificationManager {
        val manager = context.getSystemService(NotificationManager::class.java)
        if (manager.getNotificationChannel(CHANNEL) == null) {
            manager.createNotificationChannel(
                NotificationChannel(CHANNEL, "Backup", NotificationManager.IMPORTANCE_LOW).apply {
                    description = "Progress and results of the backup of photos and videos to your server"
                })
        }
        return manager
    }

    private fun open(context: Context) = PendingIntent.getActivity(
        context, 0, Intent(context, MainActivity::class.java), PendingIntent.FLAG_IMMUTABLE)

    private fun prefs(context: Context) = context.getSharedPreferences("backup", Context.MODE_PRIVATE)

    /** A run sent `sent` files: said in one notice, which the next replaces. */
    fun succeeded(context: Context, sent: Int) {
        prefs(context).edit().putInt("failedRuns", 0).apply()
        if (sent == 0) return
        val manager = channel(context)
        val what = if (sent == 1) "1 photo or video" else "$sent photos and videos"
        manager.notify(RESULT, Notification.Builder(context, CHANNEL)
            .setSmallIcon(android.R.drawable.stat_sys_upload_done)
            .setContentTitle("Backed up")
            .setContentText("$what sent to your server")
            .setAutoCancel(true)
            .setContentIntent(open(context))
            .build())
    }

    /** A run failed: after a few in a row, the user is told why. */
    fun failed(context: Context, problem: String) {
        val runs = prefs(context).getInt("failedRuns", 0) + 1
        prefs(context).edit().putInt("failedRuns", runs).apply()
        if (runs != FAILURES_TO_TELL) return
        channel(context).notify(RESULT, Notification.Builder(context, CHANNEL)
            .setSmallIcon(android.R.drawable.stat_notify_error)
            .setContentTitle("The backup keeps failing")
            .setContentText(problem)
            .setStyle(Notification.BigTextStyle().bigText(problem))
            .setAutoCancel(true)
            .setContentIntent(open(context))
            .build())
    }

    fun info(context: Context, done: Int, total: Int): ForegroundInfo {
        channel(context)
        val open = open(context)
        val notification = Notification.Builder(context, CHANNEL)
            .setSmallIcon(android.R.drawable.stat_sys_upload)
            .setContentTitle("Backing up to your server")
            .setContentText("$done of $total")
            .setProgress(total, done, false)
            .setOngoing(true)
            .setOnlyAlertOnce(true)
            .setContentIntent(open)
            .build()
        return ForegroundInfo(ID, notification, ServiceInfo.FOREGROUND_SERVICE_TYPE_DATA_SYNC)
    }
}
