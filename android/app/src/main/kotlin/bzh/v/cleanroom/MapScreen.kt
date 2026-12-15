package bzh.v.cleanroom

import android.graphics.Bitmap
import android.graphics.Canvas
import android.graphics.Paint
import android.graphics.RectF
import android.graphics.drawable.BitmapDrawable
import androidx.activity.compose.BackHandler
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.asAndroidBitmap
import androidx.compose.ui.unit.dp
import androidx.compose.ui.viewinterop.AndroidView
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Job
import kotlinx.coroutines.launch
import org.osmdroid.config.Configuration
import org.osmdroid.events.DelayedMapListener
import org.osmdroid.events.MapListener
import org.osmdroid.events.ScrollEvent
import org.osmdroid.events.ZoomEvent
import org.osmdroid.tileprovider.tilesource.TileSourceFactory
import org.osmdroid.util.GeoPoint
import org.osmdroid.views.CustomZoomButtonsController
import org.osmdroid.views.MapView
import org.osmdroid.views.overlay.Marker
import kotlin.math.ln
import kotlin.math.min
import kotlin.math.roundToInt

/** Where the map was left, kept while the app runs. */
private object MapPosition {
    var center = GeoPoint(35.0, 0.0)
    var zoom = 3.0
}

/** One point per group of photos taken nearby, regrouped as the map zooms; a point opens its photos. */
@Composable
fun MapScreen(modifier: Modifier) {
    val scope = rememberCoroutineScope()
    var picked by remember { mutableStateOf<Place?>(null) }
    var summary by remember { mutableStateOf("") }
    var error by remember { mutableStateOf<String?>(null) }
    val shown = picked
    if (shown != null) {
        BackHandler { picked = null }
        PhotoGrid(modifier, load = { offset ->
            if (offset == 0) Api.placePhotos(shown) else MediaPage(emptyList(), shown.count)
        }, header = {
            Row(Modifier.fillMaxWidth().padding(8.dp), verticalAlignment = Alignment.CenterVertically) {
                TextButton(onClick = { picked = null }) { Text("← Map") }
                Text("${shown.count} photos here", style = MaterialTheme.typography.titleMedium)
            }
        })
        return
    }
    // Tiles come from the server (which keeps them, see crates/server/src/tiles.rs) through the local relay: the
    // tile server never sees this phone. Without the relay, straight from OpenStreetMap.
    val tiles by androidx.compose.runtime.produceState<String?>(null) {
        value = runCatching {
            kotlinx.coroutines.withContext(kotlinx.coroutines.Dispatchers.IO) { unwrap(Native.relayUrl("/api/v1/tiles/")) as String }
        }.getOrDefault("")
    }
    val base = tiles ?: return
    Column(modifier.fillMaxSize()) {
        AndroidView(modifier = Modifier.weight(1f).fillMaxWidth(), factory = { context ->
            Configuration.getInstance().apply {
                // OpenStreetMap's tile policy asks for an identifying user agent.
                userAgentValue = "Cleanroom-Android/3.0 (+https://cleanroom.v.bzh)"
                osmdroidBasePath = context.cacheDir.resolve("osmdroid")
                osmdroidTileCache = context.cacheDir.resolve("osmdroid/tiles")
            }
            MapView(context).apply {
                setTileSource(if (base.isEmpty()) TileSourceFactory.MAPNIK else org.osmdroid.tileprovider.tilesource.XYTileSource(
                    "Cleanroom", 2, 19, 256, ".png", arrayOf(base),
                    "© OpenStreetMap contributors"))
                setMultiTouchControls(true)
                zoomController.setVisibility(CustomZoomButtonsController.Visibility.NEVER)
                minZoomLevel = 2.0
                maxZoomLevel = 19.0
                isVerticalMapRepetitionEnabled = false
                // No empty band beyond the poles.
                setScrollableAreaLimitLatitude(MapView.getTileSystem().maxLatitude, MapView.getTileSystem().minLatitude, 0)
                controller.setZoom(MapPosition.zoom)
                controller.setCenter(MapPosition.center)
                val loader = Loader(this, scope, onPick = { picked = it }, onLoaded = { places ->
                    summary = "${places.sumOf { it.count }} photos with a location, in ${places.size} places"
                    error = null
                }, onError = { error = it })
                addMapListener(DelayedMapListener(object : MapListener {
                    override fun onScroll(event: ScrollEvent?): Boolean {
                        MapPosition.center = mapCenter as GeoPoint
                        return false
                    }

                    override fun onZoom(event: ZoomEvent?): Boolean {
                        MapPosition.zoom = zoomLevelDouble
                        loader.load()
                        return false
                    }
                }, 300))
                onResume()
                loader.load()
            }
        }, onRelease = { it.onDetach() })
        Text(error ?: summary, Modifier.padding(horizontal = 12.dp, vertical = 6.dp),
             color = if (error != null) MaterialTheme.colorScheme.error else MaterialTheme.colorScheme.onSurfaceVariant,
             style = MaterialTheme.typography.bodySmall)
    }
}

/** Fetches the groups for the map's zoom level and draws them. */
private class Loader(val map: MapView, val scope: CoroutineScope, val onPick: (Place) -> Unit,
                     val onLoaded: (List<Place>) -> Unit, val onError: (String) -> Unit) {
    private var running: Job? = null
    private var shownZoom = -1

    fun load() {
        val zoom = map.zoomLevelDouble.roundToInt()
        if (zoom == shownZoom) return
        running?.cancel()
        running = scope.launch {
            try {
                val places = Api.places(zoom)
                shownZoom = zoom
                map.overlays.removeAll { it is Marker }
                for (place in places.reversed()) map.overlays += marker(place)
                map.invalidate()
                onLoaded(places)
                // Thumbnails arrive one by one.
                for (overlay in map.overlays.filterIsInstance<Marker>()) {
                    val place = overlay.relatedObject as Place
                    val image = Images.load("/api/v1/thumbnail?path=${encode(place.cover)}") ?: continue
                    overlay.icon = BitmapDrawable(map.resources, badge(image.asAndroidBitmap(), place.count))
                    map.invalidate()
                }
            } catch (e: Exception) {
                if (e !is kotlinx.coroutines.CancellationException) onError(e.message ?: "The map could not load")
            }
        }
    }

    private fun marker(place: Place) = Marker(map).apply {
        position = GeoPoint(place.lat, place.lon)
        relatedObject = place
        title = "${place.count} photos"
        setAnchor(Marker.ANCHOR_CENTER, Marker.ANCHOR_CENTER)
        icon = BitmapDrawable(map.resources, badge(null, place.count))
        setOnMarkerClickListener { _, _ -> onPick(place); true }
    }

    /** A rounded thumbnail (or a plain tile while it loads) with the count in a corner. */
    private fun badge(photo: Bitmap?, count: Int): Bitmap {
        val density = map.resources.displayMetrics.density
        val size = (min(76.0, 44 + ln(count.toDouble()) / ln(2.0) * 6) * density).roundToInt()
        val inset = 6 * density
        val out = Bitmap.createBitmap(size + (inset * 2).roundToInt(), size + (inset * 2).roundToInt(), Bitmap.Config.ARGB_8888)
        val canvas = Canvas(out)
        val frame = RectF(inset, inset, inset + size, inset + size)
        val radius = 10 * density
        val paint = Paint(Paint.ANTI_ALIAS_FLAG)
        paint.color = 0xFFFFFFFF.toInt()
        canvas.drawRoundRect(RectF(frame).apply { inset(-2 * density, -2 * density) }, radius, radius, paint)
        if (photo != null) {
            val side = min(photo.width, photo.height)
            val square = Bitmap.createBitmap(photo, (photo.width - side) / 2, (photo.height - side) / 2, side, side)
            val shader = android.graphics.BitmapShader(Bitmap.createScaledBitmap(square, size, size, true),
                                                       android.graphics.Shader.TileMode.CLAMP,
                                                       android.graphics.Shader.TileMode.CLAMP)
            shader.setLocalMatrix(android.graphics.Matrix().apply { setTranslate(inset, inset) })
            paint.shader = shader
            canvas.drawRoundRect(frame, radius, radius, paint)
            paint.shader = null
        } else {
            paint.color = 0xFFD7E3E0.toInt()
            canvas.drawRoundRect(frame, radius, radius, paint)
        }
        val label = count.toString()
        paint.textSize = 12 * density
        paint.typeface = android.graphics.Typeface.DEFAULT_BOLD
        val width = paint.measureText(label) + 10 * density
        val pill = RectF(out.width - width - 1, 0f, out.width.toFloat() - 1, 18 * density)
        paint.color = 0xFF0F6B5C.toInt()
        canvas.drawRoundRect(pill, 9 * density, 9 * density, paint)
        paint.color = 0xFFFFFFFF.toInt()
        canvas.drawText(label, pill.left + 5 * density, pill.bottom - 5 * density, paint)
        return out
    }
}
