package bzh.v.cleanroom

import android.app.Application
import org.json.JSONObject

class CleanroomApp : Application() {
    override fun onCreate() {
        super.onCreate()
        Account.load(this)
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
