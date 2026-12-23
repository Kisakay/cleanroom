package bzh.v.cleanroom

import androidx.compose.material.icons.filled.Search
import androidx.compose.material.icons.filled.Close
import androidx.compose.foundation.ExperimentalFoundationApi
import androidx.compose.foundation.Image
import androidx.compose.foundation.background
import androidx.compose.material.icons.filled.PlayArrow
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.aspectRatio
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.safeDrawingPadding
import androidx.compose.foundation.lazy.grid.GridCells
import androidx.compose.foundation.lazy.grid.LazyVerticalGrid
import androidx.compose.foundation.lazy.grid.itemsIndexed
import androidx.compose.foundation.lazy.grid.rememberLazyGridState
import androidx.compose.foundation.pager.HorizontalPager
import androidx.compose.foundation.pager.rememberPagerState
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateListOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.produceState
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.runtime.snapshotFlow
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.layout.ContentScale
import androidx.compose.ui.unit.dp
import androidx.compose.ui.window.Dialog
import androidx.compose.ui.window.DialogProperties

/** A remote picture: the thumbnail or preview at `path`, loaded when shown. */
@Composable
fun RemoteImage(path: String, modifier: Modifier = Modifier, crop: Boolean = true, placeholder: Boolean = true) {
    // A picture that failed to load is asked again when the server is back.
    val generation by Connection.generation.collectAsState()
    val image by produceState(Images.cached(path), path, generation) { if (value == null) value = Images.load(path) }
    val backdrop = if (placeholder) Modifier.background(MaterialTheme.colorScheme.surfaceVariant) else Modifier
    Box(modifier.then(backdrop), contentAlignment = Alignment.Center) {
        image?.let {
            Image(it, contentDescription = null, Modifier.fillMaxSize(),
                  contentScale = if (crop) ContentScale.Crop else ContentScale.Fit)
        }
    }
}

/** A grid of photos, loaded page by page, that opens the viewer. */
@Composable
fun PhotoGrid(modifier: Modifier, load: suspend (offset: Int) -> MediaPage, header: (@Composable () -> Unit)? = null,
              album: Album? = null) {
    val items = remember { mutableStateListOf<MediaItem>() }
    var total by remember { mutableIntStateOf(-1) }
    var error by remember { mutableStateOf<String?>(null) }
    var open by remember { mutableStateOf<Int?>(null) }
    val grid = rememberLazyGridState()

    // Where the next page starts on the server: it can differ from the items shown, see below.
    var next by remember { mutableIntStateOf(0) }

    suspend fun more() {
        if (total >= 0 && next >= total) return
        try {
            val page = load(next)
            total = page.total
            next += page.items.size
            // A photo added on the server while scrolling shifts the pages by one: the next page then repeats an
            // item already shown, and two tiles with the same key crash the grid. Repeats are dropped.
            val shown = items.mapTo(HashSet()) { it.path }
            items += page.items.filter { shown.add(it.path) }
            if (page.items.isEmpty()) total = next
            error = null
        } catch (e: Exception) {
            error = if (unreachable(e)) "Cannot reach your server: trying again by itself…" else e.message
        }
    }
    val generation by Connection.generation.collectAsState()
    LaunchedEffect(Unit) { more() }
    // The server is back: what failed loads now.
    LaunchedEffect(generation) { if (error != null) more() }
    LaunchedEffect(grid) {
        snapshotFlow { grid.layoutInfo.visibleItemsInfo.lastOrNull()?.index ?: 0 }.collect { last ->
            if (last >= items.size - 30 && items.isNotEmpty()) more()
        }
    }

    Column(modifier.fillMaxSize()) {
        header?.invoke()
        error?.let { Text(it, Modifier.padding(16.dp), color = MaterialTheme.colorScheme.error) }
        if (total < 0 && error == null) {
            Box(Modifier.fillMaxSize(), contentAlignment = Alignment.Center) { CircularProgressIndicator() }
        } else if (total == 0) {
            Text("No photos here yet.", Modifier.padding(16.dp))
        }
        LazyVerticalGrid(GridCells.Adaptive(104.dp), state = grid, contentPadding = PaddingValues(2.dp),
                         horizontalArrangement = Arrangement.spacedBy(2.dp), verticalArrangement = Arrangement.spacedBy(2.dp)) {
            itemsIndexed(items, key = { _, item -> item.path }) { index, item ->
                Box(Modifier.aspectRatio(1f)) {
                    // A sensitive photo shows blurred; the first tap reveals it, the next opens it.
                    RemoteImage(Blur.thumbnail(item), Modifier.fillMaxSize().clickable {
                        if (Blur.hidden(item)) Blur.reveal(item) else open = index
                    })
                    // A video's thumbnail is one of its frames: the badge tells it from a photo.
                    if (item.isVideo) VideoBadge(Modifier.align(Alignment.BottomStart).padding(4.dp))
                }
            }
        }
    }
    open?.let { start ->
        Viewer(items, start, onClose = { open = null }, album = album, onRemoved = { removed ->
            items.removeAll { it.path == removed.path }
            if (total > 0) total--
        })
    }
}

/** A list already fetched, as pages for [PhotoGrid]. */
fun fixed(list: List<MediaItem>): suspend (Int) -> MediaPage = { offset ->
    if (offset == 0) MediaPage(list, list.size) else MediaPage(emptyList(), list.size)
}

@Composable
fun PhotosScreen(modifier: Modifier) {
    var text by remember { mutableStateOf("") }
    var query by remember { mutableStateOf("") }
    var label by remember { mutableStateOf<Label?>(null) }
    val labels by produceState(emptyList<Label>()) { value = runCatching { Api.labels() }.getOrDefault(emptyList()) }
    Column(modifier.fillMaxSize()) {
        androidx.compose.material3.OutlinedTextField(
            text, { text = it }, Modifier.fillMaxWidth().padding(horizontal = 8.dp, vertical = 4.dp),
            placeholder = { Text("Search: beach at sunset, a red car, ocr:\"bakery\"…") }, singleLine = true,
            leadingIcon = { androidx.compose.material3.Icon(androidx.compose.material.icons.Icons.Filled.Search, null) },
            trailingIcon = {
                if (text.isNotEmpty()) androidx.compose.material3.IconButton(onClick = { text = ""; query = "" }) {
                    androidx.compose.material3.Icon(androidx.compose.material.icons.Icons.Filled.Close, "Clear")
                }
            },
            keyboardOptions = androidx.compose.foundation.text.KeyboardOptions(imeAction = androidx.compose.ui.text.input.ImeAction.Search),
            keyboardActions = androidx.compose.foundation.text.KeyboardActions(onSearch = { query = text.trim(); label = null }),
        )
        if (labels.isNotEmpty()) {
            androidx.compose.foundation.lazy.LazyRow(contentPadding = PaddingValues(horizontal = 8.dp),
                                                     horizontalArrangement = Arrangement.spacedBy(6.dp)) {
                items(labels.size) { i ->
                    val each = labels[i]
                    androidx.compose.material3.FilterChip(selected = label == each, onClick = {
                        label = if (label == each) null else each
                        query = ""; text = ""
                    }, label = { Text("${each.name} ${each.count}") })
                }
            }
        }
        val chosen = label
        androidx.compose.runtime.key(query, chosen?.id) {
            when {
                query.isNotEmpty() -> PhotoGrid(Modifier.weight(1f), load = { offset ->
                    if (offset == 0) Api.search(query).let { MediaPage(it, it.size) } else MediaPage(emptyList(), 0)
                })
                chosen != null -> PhotoGrid(Modifier.weight(1f), load = { offset ->
                    if (offset == 0) Api.labelPhotos(chosen).let { MediaPage(it, it.size) } else MediaPage(emptyList(), 0)
                })
                else -> PhotoGrid(Modifier.weight(1f), load = { offset -> Api.media(offset, 300) })
            }
        }
    }
}

/** A play mark in the corner of a video's tile. */
@Composable
fun VideoBadge(modifier: Modifier = Modifier) {
    Box(modifier.background(androidx.compose.ui.graphics.Color.Black.copy(alpha = 0.55f),
                            androidx.compose.foundation.shape.RoundedCornerShape(6.dp))
            .padding(horizontal = 5.dp, vertical = 1.dp)) {
        androidx.compose.material3.Icon(androidx.compose.material.icons.Icons.Filled.PlayArrow, contentDescription = "Video",
                                         Modifier.size(16.dp), tint = androidx.compose.ui.graphics.Color.White)
    }
}
