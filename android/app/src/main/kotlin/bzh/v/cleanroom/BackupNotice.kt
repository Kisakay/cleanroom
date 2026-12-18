package bzh.v.cleanroom

import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.content.Context
import android.content.Intent
import android.content.pm.ServiceInfo
import android.app.Notification
import androidx.work.ForegroundInfo

/** The notice shown while a backup runs in the foreground. */
object BackupNotice {
    private const val CHANNEL = "backup"
    private const val ID = 7

    fun info(context: Context, done: Int, total: Int): ForegroundInfo {
        val manager = context.getSystemService(NotificationManager::class.java)
        if (manager.getNotificationChannel(CHANNEL) == null) {
            manager.createNotificationChannel(
                NotificationChannel(CHANNEL, "Backup", NotificationManager.IMPORTANCE_LOW).apply {
                    description = "Shown while photos and videos are sent to your server"
                })
        }
        val open = PendingIntent.getActivity(context, 0, Intent(context, MainActivity::class.java),
                                             PendingIntent.FLAG_IMMUTABLE)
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
