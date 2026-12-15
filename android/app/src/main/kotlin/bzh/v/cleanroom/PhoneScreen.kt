package bzh.v.cleanroom

import android.net.Uri
import android.util.Size
import androidx.activity.compose.BackHandler
import androidx.compose.foundation.Image
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.aspectRatio
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.lazy.grid.GridCells
import androidx.compose.foundation.lazy.grid.LazyVerticalGrid
import androidx.compose.foundation.lazy.grid.items
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.material3.Button
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateListOf
import androidx.compose.runtime.produceState
import androidx.compose.runtime.remember
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.ImageBitmap
import androidx.compose.ui.graphics.asImageBitmap
import androidx.compose.ui.layout.ContentScale
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.unit.dp
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.withContext

/** The phone's own photos and videos, with where each stands; some can be chosen to move to the library. */
@Composable
fun PhoneScreen(modifier: Modifier, onBack: () -> Unit, onMove: (List<Uri>) -> Unit) {
    BackHandler(onBack = onBack)
    val context = LocalContext.current
    val media by produceState<List<LocalMedia>?>(null) { value = withContext(Dispatchers.IO) { Phone.media(context) } }
    val states by produceState(emptyMap<String, String>()) { value = withContext(Dispatchers.IO) { BackupDb(context).states() } }
    val chosen = remember { mutableStateListOf<Uri>() }
    Column(modifier.fillMaxSize()) {
        Row(Modifier.fillMaxWidth().padding(8.dp), verticalAlignment = Alignment.CenterVertically) {
            TextButton(onClick = onBack) { Text("← Backup") }
            Text(if (chosen.isEmpty()) "On this phone" else "${chosen.size} chosen", style = MaterialTheme.typography.titleMedium)
        }
        Text("✓ in your library · ↑ being filed · nothing: not sent yet. Tap photos to choose them.",
             Modifier.padding(horizontal = 12.dp), style = MaterialTheme.typography.bodySmall)
        LazyVerticalGrid(GridCells.Adaptive(104.dp), Modifier.weight(1f), contentPadding = PaddingValues(2.dp),
                         horizontalArrangement = Arrangement.spacedBy(2.dp), verticalArrangement = Arrangement.spacedBy(2.dp)) {
            items(media.orEmpty(), key = { it.uri.toString() }) { item ->
                val picked = item.uri in chosen
                Box(Modifier.aspectRatio(1f).clickable { if (picked) chosen.remove(item.uri) else chosen.add(item.uri) }
                        .then(if (picked) Modifier.border(3.dp, MaterialTheme.colorScheme.primary) else Modifier)) {
                    LocalThumbnail(item.uri)
                    val badge = when (states[item.uri.toString()]) {
                        "stored" -> "✓"
                        "pending" -> "↑"
                        else -> null
                    }
                    badge?.let {
                        Box(Modifier.align(Alignment.TopEnd).padding(4.dp).size(22.dp).clip(CircleShape)
                                .background(Color(0xCC0F6B5C)), contentAlignment = Alignment.Center) {
                            Text(it, color = Color.White, style = MaterialTheme.typography.labelMedium)
                        }
                    }
                    if (item.video) {
                        Text("▶", Modifier.align(Alignment.BottomStart).padding(4.dp), color = Color.White)
                    }
                }
            }
        }
        if (chosen.isNotEmpty()) {
            Button(onClick = { onMove(chosen.toList()) }, Modifier.fillMaxWidth().padding(12.dp)) {
                Text("Move ${chosen.size} to the library")
            }
        }
    }
}

private object LocalThumbnails {
    val cache = android.util.LruCache<String, ImageBitmap>(300)
}

@Composable
private fun LocalThumbnail(uri: Uri) {
    val context = LocalContext.current
    val image by produceState(LocalThumbnails.cache.get(uri.toString()), uri) {
        if (value == null) {
            value = withContext(Dispatchers.IO) {
                runCatching { context.contentResolver.loadThumbnail(uri, Size(256, 256), null).asImageBitmap() }.getOrNull()
            }?.also { LocalThumbnails.cache.put(uri.toString(), it) }
        }
    }
    Box(Modifier.fillMaxSize().background(MaterialTheme.colorScheme.surfaceVariant)) {
        image?.let { Image(it, null, Modifier.fillMaxSize(), contentScale = ContentScale.Crop) }
    }
}
