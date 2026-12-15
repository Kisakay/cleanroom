package bzh.v.cleanroom

import androidx.compose.foundation.ExperimentalFoundationApi
import androidx.compose.foundation.Image
import androidx.compose.foundation.background
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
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
    val image by produceState(Images.cached(path), path) { if (value == null) value = Images.load(path) }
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
fun PhotoGrid(modifier: Modifier, load: suspend (offset: Int) -> MediaPage, header: (@Composable () -> Unit)? = null) {
    val items = remember { mutableStateListOf<MediaItem>() }
    var total by remember { mutableIntStateOf(-1) }
    var error by remember { mutableStateOf<String?>(null) }
    var open by remember { mutableStateOf<Int?>(null) }
    val grid = rememberLazyGridState()

    suspend fun more() {
        if (total >= 0 && items.size >= total) return
        try {
            val page = load(items.size)
            total = page.total
            items += page.items
        } catch (e: Exception) {
            error = e.message
        }
    }
    LaunchedEffect(Unit) { more() }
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
                RemoteImage(item.thumbnail, Modifier.aspectRatio(1f).clickable { open = index })
            }
        }
    }
    open?.let { start -> Viewer(items, start, onClose = { open = null }) }
}

/** Full screen, swipe between photos. */
@OptIn(ExperimentalFoundationApi::class)
@Composable
fun Viewer(items: List<MediaItem>, start: Int, onClose: () -> Unit) {
    val pager = rememberPagerState(initialPage = start) { items.size }
    Dialog(onDismissRequest = onClose,
           properties = DialogProperties(usePlatformDefaultWidth = false, decorFitsSystemWindows = false)) {
    Box(Modifier.fillMaxSize().background(Color.Black)) {
        HorizontalPager(pager, Modifier.fillMaxSize(), key = { items[it].path }) { page ->
            val item = items[page]
            Box(Modifier.fillMaxSize().clickable(onClick = onClose)) {
                // The thumbnail at once, the 1600 px preview over it when it arrives.
                RemoteImage(item.thumbnail, Modifier.fillMaxSize(), crop = false, placeholder = false)
                RemoteImage(item.preview, Modifier.fillMaxSize(), crop = false, placeholder = false)
            }
        }
        val item = items[pager.currentPage]
        Column(Modifier.align(Alignment.BottomStart).fillMaxWidth().background(Color(0x99000000)).safeDrawingPadding()
                   .padding(16.dp)) {
            Text(item.name, color = Color.White, style = MaterialTheme.typography.titleSmall)
            Text(listOfNotNull(item.date?.take(10), if (item.isVideo) "video" else null,
                               "${pager.currentPage + 1} / ${items.size}").joinToString(" · "),
                 color = Color(0xCCFFFFFF), style = MaterialTheme.typography.bodySmall)
        }
    }
    }
}

@Composable
fun PhotosScreen(modifier: Modifier) {
    PhotoGrid(modifier, load = { offset -> Api.media(offset, 300) })
}
