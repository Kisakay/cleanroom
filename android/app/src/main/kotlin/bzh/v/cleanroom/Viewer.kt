package bzh.v.cleanroom

import androidx.compose.material.icons.filled.Info
import android.graphics.SurfaceTexture
import android.media.AudioAttributes
import android.media.MediaPlayer
import android.view.Surface
import android.view.TextureView
import androidx.compose.foundation.ExperimentalFoundationApi
import androidx.compose.foundation.background
import androidx.compose.foundation.clickable
import androidx.compose.foundation.gestures.awaitEachGesture
import androidx.compose.foundation.gestures.awaitFirstDown
import androidx.compose.foundation.gestures.calculatePan
import androidx.compose.foundation.gestures.calculateZoom
import androidx.compose.foundation.gestures.detectTapGestures
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.aspectRatio
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.safeDrawingPadding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.pager.HorizontalPager
import androidx.compose.foundation.pager.rememberPagerState
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.Close
import androidx.compose.material.icons.filled.Favorite
import androidx.compose.material.icons.filled.FavoriteBorder
import androidx.compose.material.icons.filled.PlayArrow
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Slider
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableFloatStateOf
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateMapOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.produceState
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.draw.clipToBounds
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.graphicsLayer
import androidx.compose.ui.input.pointer.pointerInput
import androidx.compose.ui.input.pointer.positionChanged
import androidx.compose.ui.layout.onSizeChanged
import androidx.compose.ui.unit.IntSize
import androidx.compose.ui.unit.dp
import androidx.compose.ui.viewinterop.AndroidView
import androidx.compose.ui.window.Dialog
import androidx.compose.ui.window.DialogProperties
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch

/**
 * Pinch or double-tap to zoom; while zoomed, one finger moves around the picture instead of turning the page.
 * A single tap is passed on (to show or hide the viewer's buttons).
 */
@Composable
fun Zoomable(onZoomed: (Boolean) -> Unit, onTap: () -> Unit, content: @Composable () -> Unit) {
    var scale by remember { mutableFloatStateOf(1f) }
    var offset by remember { mutableStateOf(Offset.Zero) }
    var size by remember { mutableStateOf(IntSize.Zero) }
    fun bounded(candidate: Offset): Offset {
        val maxX = size.width * (scale - 1) / 2
        val maxY = size.height * (scale - 1) / 2
        return Offset(candidate.x.coerceIn(-maxX, maxX), candidate.y.coerceIn(-maxY, maxY))
    }
    fun set(newScale: Float, newOffset: Offset) {
        val wasZoomed = scale > 1.01f
        scale = newScale.coerceIn(1f, 6f)
        offset = if (scale <= 1.01f) Offset.Zero else bounded(newOffset)
        if (wasZoomed != (scale > 1.01f)) onZoomed(scale > 1.01f)
    }
    Box(
        Modifier.fillMaxSize().clipToBounds().onSizeChanged { size = it }
            .pointerInput(Unit) {
                detectTapGestures(onTap = { onTap() }, onDoubleTap = { at ->
                    if (scale > 1.01f) set(1f, Offset.Zero)
                    else set(2.5f, Offset((size.width / 2f - at.x) * 1.5f, (size.height / 2f - at.y) * 1.5f))
                })
            }
            .pointerInput(Unit) {
                awaitEachGesture {
                    awaitFirstDown(requireUnconsumed = false)
                    do {
                        val event = awaitPointerEvent()
                        val pinch = event.changes.count { it.pressed } > 1
                        if (pinch || scale > 1.01f) {
                            set(scale * event.calculateZoom(), offset + event.calculatePan())
                            event.changes.forEach { if (it.positionChanged()) it.consume() }
                        }
                    } while (event.changes.any { it.pressed })
                }
            }
            .graphicsLayer(scaleX = scale, scaleY = scale, translationX = offset.x, translationY = offset.y),
        contentAlignment = Alignment.Center,
    ) { content() }
}

/** Android's own media player, drawn in a TextureView (so it zooms like a photo), with simple controls. */
@Composable
fun VideoPlayer(item: MediaItem, showControls: Boolean, onZoomed: (Boolean) -> Unit, onTap: () -> Unit) {
    val url by produceState<String?>(null, item.path) { value = runCatching { Api.playable(item) }.getOrNull() }
    // One player per address: created once the relay's URL is known, released when it changes or the page goes.
    var player by remember { mutableStateOf<MediaPlayer?>(null) }
    var ready by remember { mutableStateOf(false) }
    var playing by remember { mutableStateOf(false) }
    var position by remember { mutableIntStateOf(0) }
    var duration by remember { mutableIntStateOf(0) }
    var ratio by remember { mutableFloatStateOf(16f / 9f) }
    var error by remember { mutableStateOf<String?>(null) }
    var surface by remember { mutableStateOf<Surface?>(null) }

    DisposableEffect(url) {
        val source = url
        if (source == null) return@DisposableEffect onDispose {}
        val created = MediaPlayer()
        runCatching {
            created.setAudioAttributes(AudioAttributes.Builder().setUsage(AudioAttributes.USAGE_MEDIA)
                                           .setContentType(AudioAttributes.CONTENT_TYPE_MOVIE).build())
            created.setOnPreparedListener {
                duration = it.duration
                ready = true
                it.start()
                playing = true
            }
            created.setOnVideoSizeChangedListener { _, w, h -> if (w > 0 && h > 0) ratio = w.toFloat() / h }
            created.setOnCompletionListener { playing = false }
            created.setOnErrorListener { _, what, extra ->
                error = "This video cannot be played here ($what, $extra)"
                playing = false
                true
            }
            created.setDataSource(source)
            surface?.let { created.setSurface(it) }
            created.prepareAsync()
        }.onFailure { error = it.message ?: "This video cannot be played here" }
        player = created
        onDispose {
            playing = false
            ready = false
            player = null
            runCatching { created.release() }
        }
    }
    DisposableEffect(Unit) { onDispose { surface?.release() } }
    LaunchedEffect(playing, player) {
        while (playing) {
            position = runCatching { player?.currentPosition }.getOrNull() ?: position
            delay(250)
        }
    }

    Box(Modifier.fillMaxSize()) {
        Zoomable(onZoomed = onZoomed, onTap = onTap) {
            AndroidView(modifier = Modifier.fillMaxWidth().aspectRatio(ratio), factory = { context ->
                TextureView(context).apply {
                    surfaceTextureListener = object : TextureView.SurfaceTextureListener {
                        override fun onSurfaceTextureAvailable(texture: SurfaceTexture, width: Int, height: Int) {
                            val created = Surface(texture)
                            surface = created
                            runCatching { player?.setSurface(created) }
                        }
                        override fun onSurfaceTextureSizeChanged(texture: SurfaceTexture, width: Int, height: Int) {}
                        override fun onSurfaceTextureDestroyed(texture: SurfaceTexture): Boolean {
                            runCatching { player?.setSurface(null) }
                            return true
                        }
                        override fun onSurfaceTextureUpdated(texture: SurfaceTexture) {}
                    }
                }
            })
        }
        if (!ready && error == null) CircularProgressIndicator(Modifier.align(Alignment.Center), color = Color.White)
        error?.let { Text(it, Modifier.align(Alignment.Center).padding(24.dp), color = Color.White) }
        if (ready && showControls) {
            Row(Modifier.align(Alignment.BottomCenter).fillMaxWidth().background(Color(0x99000000))
                    .padding(start = 8.dp, end = 16.dp, bottom = 96.dp, top = 4.dp),
                verticalAlignment = Alignment.CenterVertically) {
                TextButton(onClick = {
                    val current = player
                    if (current != null) runCatching {
                        if (playing) { current.pause(); playing = false } else { current.start(); playing = true }
                    }
                }) { Text(if (playing) "❚❚" else "▶", color = Color.White, style = MaterialTheme.typography.titleLarge) }
                Slider(value = if (duration > 0) position.toFloat() / duration else 0f, modifier = Modifier.weight(1f),
                       onValueChange = { fraction ->
                           position = (fraction * duration).toInt()
                           runCatching { player?.seekTo(position) }
                       })
                Text(" ${clock(position)} / ${clock(duration)}", color = Color.White,
                     style = MaterialTheme.typography.bodySmall)
            }
        }
    }
}

private fun clock(ms: Int): String {
    val s = ms / 1000
    return if (s >= 3600) "%d:%02d:%02d".format(s / 3600, s / 60 % 60, s % 60) else "%d:%02d".format(s / 60, s % 60)
}

/** Full screen: swipe between photos and videos, zoom, play, mark as favourite. */
@OptIn(ExperimentalFoundationApi::class)
@Composable
fun Viewer(items: List<MediaItem>, start: Int, onClose: () -> Unit, album: Album? = null,
           onRemoved: (MediaItem) -> Unit = {}) {
    val scope = rememberCoroutineScope()
    val pager = rememberPagerState(initialPage = start) { items.size }
    var zoomed by remember { mutableStateOf(false) }
    var chrome by remember { mutableStateOf(true) }
    var playing by remember { mutableStateOf<Int?>(null) }
    val favourites = remember { mutableStateMapOf<String, Boolean>() }
    var info by remember { mutableStateOf<MediaItem?>(null) }
    LaunchedEffect(pager.currentPage) {
        zoomed = false
        playing = null
    }
    Dialog(onDismissRequest = onClose,
           properties = DialogProperties(usePlatformDefaultWidth = false, decorFitsSystemWindows = false)) {
        Box(Modifier.fillMaxSize().background(Color.Black)) {
            HorizontalPager(pager, Modifier.fillMaxSize(), key = { items[it].path }, userScrollEnabled = !zoomed) { page ->
                val item = items[page]
                when {
                    item.isVideo && playing == page ->
                        VideoPlayer(item, chrome, onZoomed = { zoomed = it }, onTap = { chrome = !chrome })
                    item.isVideo -> Box(Modifier.fillMaxSize().clickable { playing = page }, contentAlignment = Alignment.Center) {
                        RemoteImage(item.thumbnail, Modifier.fillMaxSize(), crop = false, placeholder = false)
                        Box(Modifier.size(84.dp).clip(CircleShape).background(Color(0xAA000000)),
                            contentAlignment = Alignment.Center) {
                            Icon(Icons.Filled.PlayArrow, "Play", Modifier.size(56.dp), tint = Color.White)
                        }
                    }
                    Blur.hidden(item) -> Box(Modifier.fillMaxSize(), contentAlignment = Alignment.Center) {
                        RemoteImage(Blur.thumbnail(item), Modifier.fillMaxSize(), crop = false, placeholder = false)
                        androidx.compose.material3.Button(onClick = { Blur.reveal(item) }) { Text("Show this sensitive photo") }
                    }
                    else -> Zoomable(onZoomed = { zoomed = it }, onTap = { chrome = !chrome }) {
                        // The thumbnail at once, the 1600 px preview over it when it arrives.
                        RemoteImage(item.thumbnail, Modifier.fillMaxSize(), crop = false, placeholder = false)
                        RemoteImage(item.preview, Modifier.fillMaxSize(), crop = false, placeholder = false)
                    }
                }
            }
            if (chrome) {
                val item = items[pager.currentPage]
                val favourite = favourites[item.path] ?: item.favorite
                Row(Modifier.align(Alignment.TopStart).fillMaxWidth().background(Color(0x66000000)).safeDrawingPadding()
                        .padding(horizontal = 4.dp), verticalAlignment = Alignment.CenterVertically) {
                    IconButton(onClick = onClose) { Icon(Icons.Filled.Close, "Close", tint = Color.White) }
                    Spacer(Modifier.weight(1f))
                    IconButton(onClick = { info = item }) {
                        Icon(androidx.compose.material.icons.Icons.Filled.Info, "Details", tint = Color.White)
                    }
                    IconButton(onClick = {
                        favourites[item.path] = !favourite
                        scope.launch {
                            runCatching { Api.setFavorite(item.path, !favourite) }.onFailure { favourites[item.path] = favourite }
                        }
                    }) {
                        Icon(if (favourite) Icons.Filled.Favorite else Icons.Filled.FavoriteBorder,
                             if (favourite) "Remove from favourites" else "Add to favourites",
                             tint = if (favourite) Color(0xFFFF5A6E) else Color.White)
                    }
                }
                info?.let { shown ->
                    InfoSheet(shown, album, onDismiss = { info = null }, onRemoved = {
                        info = null
                        onRemoved(shown)
                        if (items.size <= 1) onClose()
                    })
                }
                Column(Modifier.align(Alignment.BottomStart).fillMaxWidth().background(Color(0x99000000))
                           .safeDrawingPadding().padding(16.dp), verticalArrangement = Arrangement.spacedBy(2.dp)) {
                    Text(item.name, color = Color.White, style = MaterialTheme.typography.titleSmall)
                    Text(listOfNotNull(item.date?.take(10), if (item.isVideo) "video" else null,
                                       "${pager.currentPage + 1} / ${items.size}").joinToString(" · "),
                         color = Color(0xCCFFFFFF), style = MaterialTheme.typography.bodySmall)
                }
            }
        }
    }
}

/** Details of a photo, its rating, albums and similar photos. */
@OptIn(androidx.compose.material3.ExperimentalMaterial3Api::class)
@Composable
private fun InfoSheet(item: MediaItem, album: Album?, onDismiss: () -> Unit, onRemoved: () -> Unit) {
    val scope = rememberCoroutineScope()
    val context = androidx.compose.ui.platform.LocalContext.current
    val people by produceState(emptyList<String>(), item.path) { value = runCatching { Api.people(item) }.getOrDefault(emptyList()) }
    var rating by remember(item.path) { mutableIntStateOf(item.rating ?: 0) }
    var choosingAlbum by remember { mutableStateOf(false) }
    var similar by remember { mutableStateOf<List<MediaItem>?>(null) }
    var note by remember { mutableStateOf<String?>(null) }
    androidx.compose.material3.ModalBottomSheet(onDismissRequest = onDismiss) {
        Column(Modifier.fillMaxWidth().padding(horizontal = 20.dp, vertical = 8.dp), verticalArrangement = Arrangement.spacedBy(6.dp)) {
            Text(item.name, style = MaterialTheme.typography.titleMedium)
            listOfNotNull(
                item.date?.replace('T', ' ')?.take(16),
                item.camera,
                if (item.width != null && item.height != null) "${item.width} × ${item.height}" else null,
                item.size?.let { "%.1f MB".format(it / 1e6) },
                if (item.lat != null && item.lon != null) "%.5f, %.5f".format(item.lat, item.lon) else null,
            ).forEach { Text(it, style = MaterialTheme.typography.bodyMedium) }
            if (people.isNotEmpty()) Text("With " + people.joinToString(", "), style = MaterialTheme.typography.bodyMedium)
            Row(verticalAlignment = Alignment.CenterVertically) {
                (1..5).forEach { star ->
                    Text(if (star <= rating) "★" else "☆", style = MaterialTheme.typography.headlineSmall,
                         color = MaterialTheme.colorScheme.primary,
                         modifier = Modifier.clickable {
                             val chosen = if (rating == star) 0 else star
                             rating = chosen
                             scope.launch { runCatching { Api.setRating(item, chosen) } }
                         }.padding(4.dp))
                }
            }
            Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                androidx.compose.material3.OutlinedButton(onClick = { choosingAlbum = true }) { Text("Add to album") }
                androidx.compose.material3.OutlinedButton(onClick = {
                    scope.launch { similar = runCatching { Api.similar(item) }.getOrElse { note = it.message; null } }
                }) { Text("Similar photos") }
            }
            androidx.compose.material3.OutlinedButton(onClick = {
                Downloads.save(context, listOf(item))
                note = "Saving to the phone (Pictures/Cleanroom)…"
            }) { Text(if (item.isVideo) "Save the video to the phone" else "Save the photo to the phone") }
            album?.let { current ->
                androidx.compose.material3.OutlinedButton(onClick = {
                    scope.launch {
                        runCatching { Api.removeFromAlbum(current, listOf(item)) }
                            .onSuccess { onRemoved() }.onFailure { note = it.message }
                    }
                }) { Text("Remove from “${current.name}”") }
            }
            note?.let { Text(it, color = MaterialTheme.colorScheme.error) }
            Spacer(Modifier.size(24.dp))
        }
    }
    if (choosingAlbum) AlbumPicker(item, onDone = { message -> choosingAlbum = false; note = message })
    similar?.let { list ->
        Dialog(onDismissRequest = { similar = null },
               properties = DialogProperties(usePlatformDefaultWidth = false, decorFitsSystemWindows = false)) {
            androidx.compose.material3.Surface(Modifier.fillMaxSize()) {
                PhotoGrid(Modifier.fillMaxSize().safeDrawingPadding(), load = fixed(list), header = {
                    Row(Modifier.fillMaxWidth().padding(8.dp), verticalAlignment = Alignment.CenterVertically) {
                        TextButton(onClick = { similar = null }) { Text("← Back") }
                        Text("Like ${item.name}", style = MaterialTheme.typography.titleMedium)
                    }
                })
            }
        }
    }
}

/** Puts a photo in an album, or in a new one. */
@Composable
private fun AlbumPicker(item: MediaItem, onDone: (String?) -> Unit) {
    val scope = rememberCoroutineScope()
    val albums by produceState<List<Album>?>(null) { value = runCatching { Api.albums() }.getOrDefault(emptyList()) }
    var name by remember { mutableStateOf("") }
    androidx.compose.material3.AlertDialog(onDismissRequest = { onDone(null) }, title = { Text("Add to album") }, text = {
        Column(verticalArrangement = Arrangement.spacedBy(4.dp)) {
            albums.orEmpty().filter { !it.locked }.forEach { album ->
                Text(album.name, Modifier.fillMaxWidth().clickable {
                    scope.launch {
                        val result = runCatching { Api.addToAlbum(album, listOf(item)) }
                        onDone(result.fold({ "Added to “${album.name}”." }, { it.message }))
                    }
                }.padding(vertical = 10.dp), style = MaterialTheme.typography.bodyLarge)
            }
            androidx.compose.material3.OutlinedTextField(name, { name = it }, label = { Text("New album") }, singleLine = true)
        }
    }, confirmButton = {
        TextButton(enabled = name.isNotBlank(), onClick = {
            scope.launch {
                val result = runCatching { Api.addToAlbum(Api.createAlbum(name.trim()), listOf(item)) }
                onDone(result.fold({ "Added to the new album “${name.trim()}”." }, { it.message }))
            }
        }) { Text("Create and add") }
    }, dismissButton = { TextButton(onClick = { onDone(null) }) { Text("Cancel") } })
}
