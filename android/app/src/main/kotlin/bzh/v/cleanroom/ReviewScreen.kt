package bzh.v.cleanroom

import androidx.activity.compose.BackHandler
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.aspectRatio
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.material3.Button
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.unit.dp
import kotlinx.coroutines.launch

/** Pairs the server found to be the same picture: keep one (the other is set aside in duplicates/) or both. */
@Composable
fun ReviewScreen(modifier: Modifier, onBack: () -> Unit) {
    BackHandler(onBack = onBack)
    val scope = rememberCoroutineScope()
    var pairs by remember { mutableStateOf<List<Duplicate>?>(null) }
    var error by remember { mutableStateOf<String?>(null) }
    LaunchedEffect(Unit) { pairs = runCatching { Api.duplicates() }.getOrElse { error = it.message; emptyList() } }
    Column(modifier.fillMaxSize().padding(12.dp), verticalArrangement = Arrangement.spacedBy(12.dp)) {
        Row(verticalAlignment = Alignment.CenterVertically) {
            TextButton(onClick = onBack) { Text("← More") }
            Text("Review duplicates", style = MaterialTheme.typography.titleLarge)
        }
        error?.let { Text(it, color = MaterialTheme.colorScheme.error) }
        val list = pairs
        val pair = list?.firstOrNull()
        when {
            list == null -> Text("Loading…")
            pair == null -> Text("Nothing to review: every pair has been decided.")
            else -> {
                Text("${list.size} pairs to review · ${pair.label}", style = MaterialTheme.typography.bodyMedium)
                Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                    for ((path, size, dims) in listOf(Triple(pair.keep, pair.keepSize, pair.keepDims),
                                                      Triple(pair.other, pair.otherSize, pair.otherDims))) {
                        Column(Modifier.weight(1f), verticalArrangement = Arrangement.spacedBy(4.dp)) {
                            RemoteImage("/api/v1/media/preview?path=${encode(path)}", Modifier.fillMaxWidth().aspectRatio(0.75f),
                                        crop = false)
                            Text(path.substringAfterLast('/'), style = MaterialTheme.typography.labelMedium, maxLines = 2)
                            Text("$dims · %.1f MB".format(size / 1e6), style = MaterialTheme.typography.labelSmall)
                        }
                    }
                }
                fun decide(action: String) = scope.launch {
                    runCatching { Api.resolve(pair, action) }
                        .onSuccess { pairs = list.drop(1); error = null }
                        .onFailure {
                            error = if (it.message?.contains("delete", ignoreCase = true) == true)
                                "This phone may not set photos aside: unpair it in More, then pair it again."
                            else it.message
                        }
                }
                Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                    Button(onClick = { decide("confirm") }, Modifier.weight(1f)) { Text("Keep left") }
                    Button(onClick = { decide("swap") }, Modifier.weight(1f)) { Text("Keep right") }
                }
                OutlinedButton(onClick = { decide("both") }, Modifier.fillMaxWidth()) { Text("Different pictures: keep both") }
                Text("The copy not kept is moved to the library's duplicates folder, not deleted.",
                     style = MaterialTheme.typography.bodySmall)
            }
        }
    }
}
