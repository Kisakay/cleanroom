package bzh.v.cleanroom

import android.content.Context
import java.io.File
import java.io.PrintWriter
import java.io.StringWriter

/**
 * The last crash of the app, kept in its private storage and shown in the More tab, ready to copy into a bug
 * report. Nothing is sent anywhere.
 */
object Crashes {
    private fun file(context: Context) = File(context.filesDir, "last-crash.txt")

    fun install(context: Context) {
        val app = context.applicationContext
        val previous = Thread.getDefaultUncaughtExceptionHandler()
        Thread.setDefaultUncaughtExceptionHandler { thread, error ->
            runCatching {
                val trace = StringWriter().also { error.printStackTrace(PrintWriter(it)) }.toString()
                val version = app.packageManager.getPackageInfo(app.packageName, 0).versionName
                file(app).writeText("Cleanroom $version, Android ${android.os.Build.VERSION.RELEASE} " +
                                    "(${android.os.Build.MODEL}), ${java.time.Instant.now()}, thread ${thread.name}\n\n$trace")
            }
            previous?.uncaughtException(thread, error)
        }
    }

    /** The report of the last crash, if any. */
    fun last(context: Context): String? = file(context).takeIf { it.isFile }?.readText()

    fun dismiss(context: Context) {
        file(context).delete()
    }
}
