package bzh.v.cleanroom

import androidx.compose.runtime.getValue
import androidx.compose.runtime.setValue
import android.content.Context
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.verticalScroll
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.padding
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.unit.dp
import kotlinx.coroutines.launch
import org.json.JSONObject

@Composable
fun SettingsScreen(modifier: Modifier, account: JSONObject, onSignedOut: () -> Unit) {
    val context = LocalContext.current
    var reviewing by androidx.compose.runtime.remember { androidx.compose.runtime.mutableStateOf(false) }
    if (reviewing) {
        ReviewScreen(modifier, onBack = { reviewing = false })
        return
    }
    Column(modifier.fillMaxSize().verticalScroll(androidx.compose.foundation.rememberScrollState()).padding(16.dp), verticalArrangement = Arrangement.spacedBy(10.dp)) {
        Text("More", style = MaterialTheme.typography.headlineSmall)
        val stats by androidx.compose.runtime.produceState<org.json.JSONObject?>(null) { value = runCatching { Api.stats() }.getOrNull() }
        val jobs by androidx.compose.runtime.produceState(emptyList<org.json.JSONObject>()) {
            value = runCatching { Api.jobs().take(8) }.getOrDefault(emptyList())
        }
        stats?.let { s ->
            Text("Library", style = MaterialTheme.typography.titleMedium)
            Text("${s.optLong("media")} items: ${s.optLong("images")} photos, ${s.optLong("videos")} videos, " +
                 "%.1f GB".format(s.optLong("bytes") / 1e9))
            Text("${s.optLong("favorites")} favourites · ${s.optLong("albums")} albums · ${s.optLong("undated")} undated")
        }
        stats?.let { s ->
            if (s.optLong("pending_review") > 0) {
                androidx.compose.material3.Button(onClick = { reviewing = true }) {
                    Text("Review ${s.optLong("pending_review")} possible duplicates")
                }
            }
        }
        val storage by androidx.compose.runtime.produceState<org.json.JSONObject?>(null) {
            value = runCatching { Api.storage() }.getOrNull()
        }
        storage?.let { s ->
            for ((key, title) in listOf("by_year" to "By year", "by_camera" to "By camera")) {
                val lines = s.optJSONArray(key) ?: continue
                Text(title, style = MaterialTheme.typography.titleSmall)
                (0 until minOf(lines.length(), 6)).map { lines.getJSONObject(it) }.forEach { line ->
                    Text("${line.optString("label")}: ${line.optLong("count")} · %.1f GB".format(line.optLong("bytes") / 1e9),
                         style = MaterialTheme.typography.bodySmall)
                }
            }
        }
        if (jobs.isNotEmpty()) {
            Text("Server jobs", style = MaterialTheme.typography.titleMedium)
            jobs.forEach { job ->
                val progress = job.optJSONObject("progress")
                val detail = progress?.let { " ${it.optLong("current")}/${it.optLong("total")}" } ?: ""
                Text("${job.optString("kind")} · ${job.optString("state")}$detail", style = MaterialTheme.typography.bodySmall)
            }
        }
        val update by androidx.compose.runtime.produceState<Release?>(null) { value = Updater.available(context) }
        val scope = androidx.compose.runtime.rememberCoroutineScope()
        var updating by androidx.compose.runtime.remember { androidx.compose.runtime.mutableStateOf<String?>(null) }
        update?.let { release ->
            Text("Update", style = MaterialTheme.typography.titleMedium)
            Text("Version ${release.versionName} is on the server (%.1f MB).".format(release.size / 1e6))
            androidx.compose.material3.Button(enabled = updating == null, onClick = {
                updating = "Downloading…"
                scope.launch {
                    updating = try {
                        Updater.install(context, release)
                        "Android asks you to confirm the update."
                    } catch (e: Exception) {
                        e.message ?: "The update failed"
                    }
                }
            }) { Text("Update the app") }
            updating?.let { Text(it, style = MaterialTheme.typography.bodySmall) }
        }
        Text("Security", style = MaterialTheme.typography.titleMedium)
        val activity = context as android.app.Activity
        var lock by androidx.compose.runtime.remember { androidx.compose.runtime.mutableStateOf(AppLock.enabled(context)) }
        androidx.compose.foundation.layout.Row(verticalAlignment = androidx.compose.ui.Alignment.CenterVertically) {
            Text("Lock the app with your fingerprint or PIN", Modifier.weight(1f))
            androidx.compose.material3.Switch(checked = lock, enabled = lock || AppLock.available(context), onCheckedChange = {
                lock = it
                AppLock.setEnabled(activity, it)
            })
        }
        Text(if (AppLock.available(context)) "Also hides the app's content from recent apps and screenshots."
             else "Set a screen lock on the phone to use this.", style = MaterialTheme.typography.bodySmall)
        var crash by androidx.compose.runtime.remember { androidx.compose.runtime.mutableStateOf(Crashes.last(context)) }
        crash?.let { report ->
            Text("The app crashed", style = MaterialTheme.typography.titleMedium)
            Text(report.lineSequence().take(4).joinToString("\n"), style = MaterialTheme.typography.bodySmall,
                 fontFamily = FontFamily.Monospace)
            androidx.compose.foundation.layout.Row {
                androidx.compose.material3.TextButton(onClick = {
                    val clipboard = context.getSystemService(android.content.ClipboardManager::class.java)
                    clipboard.setPrimaryClip(android.content.ClipData.newPlainText("Cleanroom crash", report))
                }) { Text("Copy the report") }
                androidx.compose.material3.TextButton(onClick = { Crashes.dismiss(context); crash = null }) { Text("Dismiss") }
            }
        }
        Text("Server", style = MaterialTheme.typography.titleMedium)
        Text(account.text("url"))
        Text("Signed in as ${account.text("username")}")
        account.text("fingerprint").takeIf { it.isNotEmpty() }?.let {
            Text("Certificate", style = MaterialTheme.typography.titleSmall)
            Text(it, fontFamily = FontFamily.Monospace, style = MaterialTheme.typography.bodySmall)
        }
        Text("This phone signs in with a key of its own (Ed25519 and SLH-DSA, post-quantum), kept in the app's " +
             "private storage. The server's owner can revoke it from the dashboard.",
             style = MaterialTheme.typography.bodySmall)
        OutlinedButton(onClick = {
            runCatching { unwrap(Native.signOut()) }
            Images.clear()
            BackupWorker.automatic(context, false)
            context.getSharedPreferences("backup", Context.MODE_PRIVATE).edit().clear().apply()
            onSignedOut()
        }) { Text("Unpair this phone") }
    }
}
