package bzh.v.cleanroom

import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.withContext
import org.json.JSONArray
import org.json.JSONObject
import java.net.URLEncoder

/**
 * The Rust side (crates/mobile): the Cleanroom client, with pinned TLS and the device's hybrid post-quantum key.
 * Each call answers JSON, {"ok": ...} or {"error": "..."}; [bytes] answers the raw body or null.
 */
object Native {
    init {
        System.loadLibrary("cleanroom_mobile")
    }

    @JvmStatic external fun init(dir: String): String
    @JvmStatic external fun probe(url: String): String
    @JvmStatic external fun pair(url: String, fingerprint: String, username: String, password: String, totp: String,
                                 device: String): String
    @JvmStatic external fun signOut(): String
    @JvmStatic external fun call(method: String, path: String, body: String): String
    @JvmStatic external fun bytes(path: String): ByteArray?
    @JvmStatic external fun relayUrl(path: String): String
    @JvmStatic external fun sha256(fd: Int): String
    @JvmStatic external fun uploadState(sha: String): String
    @JvmStatic external fun uploadStates(shas: String): String
    @JvmStatic external fun upload(fd: Int, sha: String, name: String, modified: Long): String
}

class ServerError(message: String) : Exception(message)

/** The `ok` value of a reply, or the `error` thrown. */
fun unwrap(reply: String): Any? {
    val json = JSONObject(reply)
    if (json.has("error")) throw ServerError(json.getString("error"))
    return json.opt("ok").takeUnless { it == JSONObject.NULL }
}

fun encode(value: String): String = URLEncoder.encode(value, "UTF-8")

/** The server's API, off the main thread. */
object Api {
    suspend fun get(path: String): Any? = withContext(Dispatchers.IO) { unwrap(Native.call("GET", path, "")) }

    suspend fun post(path: String, body: JSONObject? = null): Any? =
        withContext(Dispatchers.IO) { unwrap(Native.call("POST", path, body?.toString() ?: "")) }

    suspend fun media(offset: Int, limit: Int): MediaPage =
        MediaPage.from(get("/api/v1/media?offset=$offset&limit=$limit") as JSONObject)

    suspend fun favorites(offset: Int, limit: Int): MediaPage =
        MediaPage.from(get("/api/v1/media?favorite=true&offset=$offset&limit=$limit") as JSONObject)

    suspend fun setFavorite(path: String, favorite: Boolean) {
        post("/api/v1/media/update", JSONObject().put("path", path).put("favorite", favorite))
    }

    /** A local URL Android's media player can read the original from (see the relay in crates/mobile). */
    suspend fun playable(item: MediaItem): String =
        withContext(Dispatchers.IO) { unwrap(Native.relayUrl(item.original)) as String }

    suspend fun albums(): List<Album> {
        val list = get("/api/v1/albums") as JSONArray
        return (0 until list.length()).map { Album.from(list.getJSONObject(it)) }
    }

    suspend fun albumItems(id: Long, offset: Int, limit: Int): MediaPage =
        MediaPage.from(get("/api/v1/albums/$id/items?offset=$offset&limit=$limit") as JSONObject)

    suspend fun places(zoom: Int): List<Place> {
        val list = get("/api/v1/places?zoom=$zoom") as JSONArray
        return (0 until list.length()).map { Place.from(list.getJSONObject(it)) }
    }

    suspend fun placePhotos(place: Place): MediaPage = MediaPage.from(get(
        "/api/v1/places/photos?south=${place.south}&west=${place.west}&north=${place.north}&east=${place.east}&limit=500"
    ) as JSONObject)
}

data class MediaItem(val path: String, val kind: String?, val date: String?, val lat: Double?, val lon: Double?,
                     val favorite: Boolean = false) {
    val isVideo get() = kind == "video"
    val thumbnail get() = "/api/v1/thumbnail?path=${encode(path)}"
    val preview get() = "/api/v1/media/preview?path=${encode(path)}"
    val original get() = "/api/v1/media/original?path=${encode(path)}"
    val name get() = path.substringAfterLast('/')

    companion object {
        fun from(json: JSONObject) = MediaItem(
            json.getString("path"),
            json.optString("kind").ifEmpty { null },
            json.optString("date").ifEmpty { null },
            if (json.isNull("lat")) null else json.optDouble("lat"),
            if (json.isNull("lon")) null else json.optDouble("lon"),
            json.optBoolean("favorite"),
        )
    }
}

data class MediaPage(val items: List<MediaItem>, val total: Int) {
    companion object {
        fun from(json: JSONObject): MediaPage {
            val items = json.getJSONArray("items")
            return MediaPage((0 until items.length()).map { MediaItem.from(items.getJSONObject(it)) }, json.optInt("total"))
        }
    }
}

data class Album(val id: Long, val name: String, val count: Int, val cover: String?, val locked: Boolean) {
    companion object {
        fun from(json: JSONObject) = Album(
            json.getLong("id"), json.getString("name"), json.optInt("count"),
            json.optString("cover").ifEmpty { null }?.takeUnless { json.isNull("cover") },
            json.optBoolean("locked"),
        )
    }
}

data class Place(val lat: Double, val lon: Double, val count: Int, val cover: String,
                 val south: Double, val west: Double, val north: Double, val east: Double) {
    companion object {
        fun from(json: JSONObject) = Place(
            json.getDouble("lat"), json.getDouble("lon"), json.getInt("count"), json.getString("cover"),
            json.getDouble("south"), json.getDouble("west"), json.getDouble("north"), json.getDouble("east"),
        )
    }
}
