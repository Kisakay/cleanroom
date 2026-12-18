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
    var mobileData by remember { mutableStateOf(prefs.getBoolean("mobileData", false)) }
    var counts by remember { mutableStateOf(emptyMap<String, Int>()) }
    var phoneCount by remember { mutableStateOf(0) }
    var message by remember { mutableStateOf<String?>(null) }
    var freeing by remember { mutableStateOf<List<Uri>>(emptyList()) }
    var refresh by remember { mutableStateOf(0) }
    var checking by remember { mutableStateOf<Int?>(null) }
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
    /** Removes from the phone what the server confirms, right now, it has filed: all of it, or only `only`. */
    /**
     * Removes what the server holds now. With `keepRest`, photos of a move the server has not filed yet keep their
     * move: they are offered again the next time this screen opens.
     */
    suspend fun freeNow(only: Set<String>?, keepRest: Boolean = false) {
        // Sent or filed: a photo pending when the backup ended may be filed by now, so the server is asked about both.
        val candidates = withContext(Dispatchers.IO) {
            BackupDb(context).sent().filter { (uri, _) -> only == null || uri.toString() in only }
        }
        if (candidates.isEmpty()) {
            message = "Nothing to remove yet: the server has not filed these photos."
            return
        }
        // Asked again right now, a thousand at a time: only what the server still holds is removed.
        checking = candidates.size
        val safe = try {
            withContext(Dispatchers.IO) {
                val db = BackupDb(context)
                candidates.chunked(1000).flatMap { chunk ->
                    val states = unwrap(Native.uploadStates(org.json.JSONArray(chunk.map { it.second }).toString()))
                        as org.json.JSONObject
                    chunk.filter { (uri, sha) ->
                        val state = states.optString(sha)
                        if (state.isNotEmpty()) db.setState(uri, state)
                        state == "stored"
                    }
                }.map { it.first }
            }
        } catch (e: Exception) {
            message = "Could not check with the server: ${e.message}"
            return
        } finally {
            checking = null
        }
        if (keepRest) {
            val removed = safe.map { it.toString() }.toSet()
            val rest = if (only == null) {
                if (candidates.size > safe.size) "*" else null
            } else {
                (only - removed).takeIf { it.isNotEmpty() }?.joinToString("\n")
            }
            prefs.edit().apply { if (rest == null) remove("move") else putString("move", rest) }.apply()
            if (rest != null) message = "${candidates.size - safe.size} photos are still being filed: they will be " +
                                        "offered again when you come back here."
        }
        if (safe.isEmpty()) {
            if (!keepRest) message = "Nothing to remove yet: the server has not filed these photos."
            return
        }
        freeing = safe
        val request = MediaStore.createDeleteRequest(context.contentResolver, safe)
        delete.launch(IntentSenderRequest.Builder(request.intentSender).build())
    }
    val work by remember { WorkManager.getInstance(context).getWorkInfosForUniqueWorkFlow(BackupWorker.NOW) }
        .collectAsState(initial = emptyList())
    var browsing by remember { mutableStateOf(false) }
    val running = work.firstOrNull { it.state == WorkInfo.State.RUNNING }
    val waiting = running == null && work.any { it.state == WorkInfo.State.ENQUEUED }

    // A move (backup, then removal) that has just finished: remove what was filed.
    val finished = work.firstOrNull { it.state.isFinished }
    LaunchedEffect(finished?.id, finished?.state) {
        val move = prefs.getString("move", null) ?: return@LaunchedEffect
        if (finished == null || running != null) return@LaunchedEffect
        freeNow(if (move == "*") null else move.split("\n").toSet(), keepRest = true)
    }
    LaunchedEffect(allowed, running?.state, running?.progress, refresh) {
        counts = withContext(Dispatchers.IO) { BackupDb(context).counts() }
        if (allowed) phoneCount = withContext(Dispatchers.IO) { Phone.media(context).size }
    }

    if (browsing) {
        PhoneScreen(modifier, onBack = { browsing = false; refresh++ }, onMove = { uris ->
            browsing = false
            BackupWorker.move(context, uris)
        })
        return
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
                    val filing = info.progress.getInt("filing", 0)
                    if (filing > 0) Text("Waiting for the server to file $filing photos…")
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
        Button(enabled = running == null, onClick = { BackupWorker.move(context, null) }) {
            Text("Move everything to the library")
        }
        Text("Sends what the server does not have, waits until it is filed, then removes it from the phone (Android " +
             "asks you to confirm).", style = MaterialTheme.typography.bodySmall)
        Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
            OutlinedButton(enabled = running == null, onClick = { BackupWorker.now(context) }) {
                Text(if (running == null) "Back up only" else "Backing up…")
            }
            OutlinedButton(onClick = { browsing = true }) { Text("On this phone") }
        }
        Row(verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(12.dp)) {
            Switch(automatic, onCheckedChange = {
                automatic = it
                prefs.edit().putBoolean("automatic", it).apply()
                BackupWorker.automatic(context, it)
            })
            Column {
                Text("Back up by itself")
                Text("New photos and videos are sent as soon as they appear, and everything is checked every 6 hours.",
                     style = MaterialTheme.typography.bodySmall)
            }
        }
        Row(verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(12.dp)) {
            Switch(mobileData, enabled = automatic, onCheckedChange = {
                mobileData = it
                prefs.edit().putBoolean("mobileData", it).apply()
                BackupWorker.automatic(context, automatic)
            })
            Column {
                Text("Also on mobile data")
                Text(if (mobileData) "Sends right away, Wi-Fi or not." else "Waits for Wi-Fi.",
                     style = MaterialTheme.typography.bodySmall)
            }
        }
        // Android's "media management" access: with it, removing photos the server holds needs no confirmation.
        var trusted by remember { mutableStateOf(MediaStore.canManageMedia(context)) }
        val grant = androidx.activity.compose.rememberLauncherForActivityResult(
            androidx.activity.result.contract.ActivityResultContracts.StartActivityForResult()) {
            trusted = MediaStore.canManageMedia(context)
        }
        Row(verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(12.dp)) {
            Switch(trusted, onCheckedChange = {
                // Granted or withdrawn in Android's settings only; the switch shows the answer on return.
                grant.launch(android.content.Intent(android.provider.Settings.ACTION_REQUEST_MANAGE_MEDIA,
                                                    android.net.Uri.parse("package:${context.packageName}")))
            })
            Column {
                Text("Remove without asking")
                Text("Lets Cleanroom remove photos and videos from the phone without a confirmation each time. Only " +
                     "what the server confirms it holds is ever removed.", style = MaterialTheme.typography.bodySmall)
            }
        }
        Text("Free up space", style = MaterialTheme.typography.titleMedium)
        Text("Removes from the phone the photos and videos that the server confirms are in your library." +
             if (trusted) "" else " Android asks you to confirm.", style = MaterialTheme.typography.bodySmall)
        OutlinedButton(enabled = running == null && checking == null && (counts["stored"] ?: 0) > 0,
                       onClick = { message = null; scope.launch { freeNow(null) } }) {
            Text(checking?.let { "Checking $it photos with the server…" } ?: "Free up space")
        }
        message?.let { Text(it) }
        if (running == null) {
            BackupWorker.lastProblem(context)?.let {
                Text("Last backup: $it", color = MaterialTheme.colorScheme.error, style = MaterialTheme.typography.bodySmall)
            }
        }
    }
}
