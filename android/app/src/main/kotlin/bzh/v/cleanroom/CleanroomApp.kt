package bzh.v.cleanroom

import android.app.Application
import org.json.JSONObject

class CleanroomApp : Application() {
    override fun onCreate() {
        super.onCreate()
        Crashes.install(this)
        Account.load(this)
        Images.init(this)
        Connection.start(this)
        // Keep watching for new photos after an update or anything that dropped the watch.
        if (Account.current != null) BackupWorker.watch(this, androidx.work.ExistingWorkPolicy.KEEP)
    }
}

/** The paired server, if any. */
object Account {
    var current: JSONObject? = null
        private set

    fun load(app: Application) {
        current = runCatching { unwrap(Native.init(app.filesDir.resolve("cleanroom").path)) as? JSONObject }.getOrNull()
    }

    fun set(account: JSONObject?) {
        current = account
    }
}
