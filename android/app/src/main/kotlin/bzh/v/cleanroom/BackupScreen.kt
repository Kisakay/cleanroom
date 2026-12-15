package bzh.v.cleanroom

import android.Manifest
import android.app.Activity
import android.content.Context
import android.content.pm.PackageManager
import android.net.Uri
import android.provider.MediaStore
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.IntentSenderRequest
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.Button
import androidx.compose.material3.Card
import androidx.compose.material3.LinearProgressIndicator
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.Switch
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.unit.dp
import androidx.core.content.ContextCompat
import androidx.work.WorkInfo
import androidx.work.WorkManager
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext

private val mediaPermissions = arrayOf(Manifest.permission.READ_MEDIA_IMAGES, Manifest.permission.READ_MEDIA_VIDEO,
                                       Manifest.permission.ACCESS_MEDIA_LOCATION, Manifest.permission.POST_NOTIFICATIONS)

private fun granted(context: Context) = listOf(Manifest.permission.READ_MEDIA_IMAGES, Manifest.permission.ACCESS_MEDIA_LOCATION)
    .all { ContextCompat.checkSelfPermission(context, it) == PackageManager.PERMISSION_GRANTED }

@Composable
fun BackupScreen(modifier: Modifier) {
    val context = LocalContext.current
    val scope = rememberCoroutineScope()
    val prefs = remember { context.getSharedPreferences("backup", Context.MODE_PRIVATE) }
    var allowed by remember { mutableStateOf(granted(context)) }
    var automatic by remember { mutableStateOf(prefs.getBoolean("automatic", false)) }
    var counts by remember { mutableStateOf(emptyMap<String, Int>()) }
    var phoneCount by remember { mutableStateOf(0) }
    var message by remember { mutableStateOf<String?>(null) }
    var freeing by remember { mutableStateOf<List<Uri>>(emptyList()) }
    var refresh by remember { mutableStateOf(0) }
    val ask = rememberLauncherForActivityResult(ActivityResultContracts.RequestMultiplePermissions()) {
        allowed = granted(context)
    }
    val delete = rememberLauncherForActivityResult(ActivityResultContracts.StartIntentSenderForResult()) { result ->
        if (result.resultCode == Activity.RESULT_OK) {
            val db = BackupDb(context)
            freeing.forEach(db::forget)
            message = "${freeing.size} photos and videos removed from the phone: they stay in your library."
            refresh++
        }
        freeing = emptyList()
    }
    val work by remember { WorkManager.getInstance(context).getWorkInfosForUniqueWorkFlow(BackupWorker.NOW) }
        .collectAsState(initial = emptyList())
    val running = work.firstOrNull { it.state == WorkInfo.State.RUNNING }
    val waiting = running == null && work.any { it.state == WorkInfo.State.ENQUEUED }

    LaunchedEffect(allowed, running?.state, running?.progress, refresh) {
        counts = withContext(Dispatchers.IO) { BackupDb(context).counts() }
        if (allowed) phoneCount = withContext(Dispatchers.IO) { Phone.media(context).size }
    }

    Column(modifier.fillMaxSize().verticalScroll(rememberScrollState()).padding(16.dp),
           verticalArrangement = Arrangement.spacedBy(16.dp)) {
        Text("Backup", style = MaterialTheme.typography.headlineSmall)
        if (!allowed) {
            Text("Cleanroom needs to read your photos and videos to back them up, including where they were taken " +
                 "(for the map).")
            Button(onClick = { ask.launch(mediaPermissions) }) { Text("Allow") }
            return@Column
        }
        Card(Modifier.fillMaxWidth()) {
            Column(Modifier.padding(16.dp), verticalArrangement = Arrangement.spacedBy(6.dp)) {
                val stored = counts["stored"] ?: 0
                val pending = counts["pending"] ?: 0
                Text("$phoneCount photos and videos on this phone", style = MaterialTheme.typography.titleMedium)
                Text("$stored in your library" + if (pending > 0) ", $pending being filed" else "")
                (counts["rejected"] ?: 0).takeIf { it > 0 }?.let { Text("$it removed from the library on purpose: kept here") }
                if (waiting) Text("Waiting for the network or to try again.")
                running?.let { info ->
                    val done = info.progress.getInt("done", 0)
                    val total = info.progress.getInt("total", 0)
                    if (total > 0) {
                        LinearProgressIndicator(progress = { done.toFloat() / total }, Modifier.fillMaxWidth())
                        Text("Checking $done of $total, ${info.progress.getInt("sent", 0)} sent")
                    } else {
                        Text("Starting…")
                    }
                }
            }
        }
        Button(enabled = running == null, onClick = { BackupWorker.now(context) }) {
            Text(if (running == null) "Back up now" else "Backing up…")
        }
        Row(verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(12.dp)) {
            Switch(automatic, onCheckedChange = {
                automatic = it
                prefs.edit().putBoolean("automatic", it).apply()
                BackupWorker.automatic(context, it)
            })
            Text("Back up by itself, on Wi-Fi")
        }
        Text("Free up space", style = MaterialTheme.typography.titleMedium)
        Text("Removes from the phone the photos and videos that the server confirms are in your library. Android " +
             "asks you to confirm.", style = MaterialTheme.typography.bodySmall)
        OutlinedButton(enabled = running == null && (counts["stored"] ?: 0) > 0, onClick = {
            scope.launch {
                // Asked again right now: only what the server still has is removed.
                val safe = withContext(Dispatchers.IO) {
                    BackupDb(context).stored().filter { (_, sha) ->
                        runCatching { unwrap(Native.uploadState(sha)) == "stored" }.getOrDefault(false)
                    }.map { it.first }
                }
                if (safe.isEmpty()) {
                    message = "Nothing to remove."
                    return@launch
                }
                freeing = safe
                val request = MediaStore.createDeleteRequest(context.contentResolver, safe)
                delete.launch(IntentSenderRequest.Builder(request.intentSender).build())
            }
        }) { Text("Free up space") }
        message?.let { Text(it) }
        if (running == null) {
            BackupWorker.lastProblem(context)?.let {
                Text("Last backup: $it", color = MaterialTheme.colorScheme.error, style = MaterialTheme.typography.bodySmall)
            }
        }
    }
}
