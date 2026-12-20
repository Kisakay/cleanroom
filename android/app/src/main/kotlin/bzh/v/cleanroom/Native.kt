package bzh.v.cleanroom

import androidx.compose.runtime.getValue
import androidx.compose.runtime.setValue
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
    @JvmStatic external fun reset(): String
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
    suspend fun get(path: String): Any? = withContext(Dispatchers.IO) { watched { unwrap(Native.call("GET", path, "")) } }

    suspend fun post(path: String, body: JSONObject? = null): Any? =
        withContext(Dispatchers.IO) { watched { unwrap(Native.call("POST", path, body?.toString() ?: "")) } }

    /** Tells [Connection] whether the server answered. */
    private inline fun <T> watched(call: () -> T): T =
        try {
            call().also { Connection.reached() }
        } catch (e: Exception) {
            if (unreachable(e)) Connection.lost(e) else Connection.reached()
            throw e
        }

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

    private fun items(results: JSONObject): List<MediaItem> {
        val hits = results.getJSONArray("hits")
        return (0 until hits.length()).map { MediaItem.from(hits.getJSONObject(it).getJSONObject("item")) }
    }

    /** AI search: what a photo shows, in a few words (any language; English is the most precise). */
    suspend fun search(text: String): List<MediaItem> = items(get("/api/v1/search?q=${encode(text)}&limit=300") as JSONObject)

    suspend fun similar(item: MediaItem): List<MediaItem> =
        items(get("/api/v1/similar?path=${encode(item.path)}&limit=60") as JSONObject)

    suspend fun labels(): List<Label> {
        val list = get("/api/v1/labels") as JSONArray
        return (0 until list.length()).map { Label.from(list.getJSONObject(it)) }.filter { it.count > 0 }
    }

    suspend fun labelPhotos(label: Label): List<MediaItem> = items(get("/api/v1/labels/${label.id}?limit=1000") as JSONObject)

    suspend fun people(): List<PersonInfo> {
        val list = get("/api/v1/people") as JSONArray
        return (0 until list.length()).map { PersonInfo.from(list.getJSONObject(it)) }.filter { !it.hidden }
    }

    suspend fun personPhotos(person: PersonInfo, offset: Int, limit: Int): MediaPage =
        MediaPage.from(get("/api/v1/people/${person.id}/photos?offset=$offset&limit=$limit") as JSONObject)

    suspend fun renamePerson(person: PersonInfo, name: String) = withContext(Dispatchers.IO) {
        unwrap(Native.call("PATCH", "/api/v1/people/${person.id}", JSONObject().put("name", name).toString()))
    }

    /** The people recognised in a photo, by name when they have one. */
    suspend fun people(item: MediaItem): List<String> {
        val faces = (get("/api/v1/media/details?path=${encode(item.path)}") as JSONObject).optJSONArray("faces") ?: JSONArray()
        return (0 until faces.length()).map { faces.getJSONObject(it).optString("name").ifEmpty { "Someone" } }
    }

    suspend fun setRating(item: MediaItem, rating: Int) {
        post("/api/v1/media/update", JSONObject().put("path", item.path).put("rating", rating))
    }

    /** Paths the content rules blur (sensitive photos). */
    suspend fun blurred(): Set<String> {
        val list = get("/api/v1/sensitive") as JSONArray
        return (0 until list.length()).map { list.getString(it) }.toSet()
    }

    suspend fun stats(): JSONObject = get("/api/v1/stats") as JSONObject

    suspend fun jobs(): List<JSONObject> {
        val list = get("/api/v1/jobs") as JSONArray
        return (0 until list.length()).map { list.getJSONObject(it) }
    }

    suspend fun createAlbum(name: String): Album = Album.from(post("/api/v1/albums", JSONObject().put("name", name)) as JSONObject)

    suspend fun addToAlbum(album: Album, items: List<MediaItem>) {
        post("/api/v1/albums/${album.id}/items", JSONObject().put("paths", JSONArray(items.map { it.path })))
    }

    suspend fun removeFromAlbum(album: Album, items: List<MediaItem>) {
        post("/api/v1/albums/${album.id}/items/remove", JSONObject().put("paths", JSONArray(items.map { it.path })))
    }

    suspend fun duplicates(): List<Duplicate> {
        val list = get("/api/v1/duplicates") as JSONArray
        return (0 until list.length()).map { Duplicate.from(list.getJSONObject(it)) }
    }

    /** `confirm` keeps the first, `swap` the second, `both` keeps both. */
    suspend fun resolve(pair: Duplicate, action: String) {
        post("/api/v1/duplicates/${pair.id}", JSONObject().put("action", action))
    }

    suspend fun storage(): JSONObject = get("/api/v1/storage") as JSONObject

    /** Protects an album with a password, or (`null`) removes it. */
    suspend fun setAlbumPassword(album: Album, password: String?) {
        post("/api/v1/albums/${album.id}/password", JSONObject().put("password", password ?: JSONObject.NULL))
    }

    suspend fun lockAlbum(album: Album) { post("/api/v1/albums/${album.id}/lock") }

    /** A read-only link to an album, valid `days` days; returns the token. */
    suspend fun share(album: Album, days: Int, password: String?): String {
        val body = JSONObject().put("days", days).put("password", password?.takeIf { it.isNotEmpty() } ?: JSONObject.NULL)
        return (post("/api/v1/albums/${album.id}/shares", body) as JSONObject).getString("token")
    }

    suspend fun albums(): List<Album> {
        val list = get("/api/v1/albums") as JSONArray
        return (0 until list.length()).map { Album.from(list.getJSONObject(it)) }
    }

    /** Sets the order an album is shown in, here and on the dashboard. */
    suspend fun setAlbumSort(album: Album, sort: String) = withContext(Dispatchers.IO) {
        unwrap(Native.call("PATCH", "/api/v1/albums/${album.id}", JSONObject().put("sort", sort).toString()))
    }

    /** Every item of an album, page after page. */
    suspend fun allAlbumItems(id: Long): List<MediaItem> {
        val out = mutableListOf<MediaItem>()
        while (true) {
            val page = albumItems(id, out.size, 500)
            out += page.items
            if (page.items.isEmpty() || out.size >= page.total) return out.distinctBy { it.path }
        }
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
                     val favorite: Boolean = false, val camera: String? = null, val size: Long? = null,
                     val width: Int? = null, val height: Int? = null, val rating: Int? = null) {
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
            json.optString("camera").ifEmpty { null }?.takeUnless { json.isNull("camera") },
            if (json.isNull("size")) null else json.optLong("size"),
            if (json.isNull("width")) null else json.optInt("width"),
            if (json.isNull("height")) null else json.optInt("height"),
            if (json.isNull("rating")) null else json.optInt("rating"),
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

data class Album(val id: Long, val name: String, val count: Int, val cover: String?, val locked: Boolean,
                 val sort: String = "date_asc") {
    companion object {
        fun from(json: JSONObject) = Album(
            json.getLong("id"), json.getString("name"), json.optInt("count"),
            json.optString("cover").ifEmpty { null }?.takeUnless { json.isNull("cover") },
            json.optBoolean("locked"),
            json.optString("sort").ifEmpty { "date_asc" },
        )

        /** The orders an album can be shown in: server value and label. */
        val SORTS = listOf(
            "date_desc" to "Newest first",
            "date_asc" to "Oldest first",
            "file_name" to "File name",
            "largest" to "Largest first",
            "name" to "Folder",
            "manual" to "Own order",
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

data class Label(val id: String, val name: String, val count: Int) {
    companion object {
        fun from(json: JSONObject) = Label(json.get("id").toString(), json.getString("name"), json.optInt("count"))
    }
}

data class PersonInfo(val id: Long, val name: String?, val photos: Int, val coverFace: Long?, val hidden: Boolean) {
    val label get() = name ?: "Unnamed"
    val face get() = coverFace?.let { "/api/v1/faces/$it/thumbnail" }

    companion object {
        fun from(json: JSONObject) = PersonInfo(
            json.getLong("id"), json.optString("name").ifEmpty { null }?.takeUnless { json.isNull("name") },
            json.optInt("photos"), if (json.isNull("cover_face")) null else json.optLong("cover_face"),
            json.optBoolean("hidden"),
        )
    }
}

/** Sensitive photos: blurred everywhere (the server sends a blurred picture) until one is tapped. */
object Blur {
    var paths by androidx.compose.runtime.mutableStateOf(emptySet<String>())
    val revealed = androidx.compose.runtime.mutableStateListOf<String>()

    fun hidden(item: MediaItem) = item.path in paths && item.path !in revealed

    fun thumbnail(item: MediaItem) = if (hidden(item)) "${item.thumbnail}&blur=1" else item.thumbnail

    fun preview(item: MediaItem) = if (hidden(item)) "${item.preview}&blur=1" else item.preview

    fun reveal(item: MediaItem) {
        if (item.path !in revealed) revealed.add(item.path)
    }

    suspend fun reload() {
        runCatching { Api.blurred() }.onSuccess { paths = it }
    }
}

data class Duplicate(val id: Long, val keep: String, val other: String, val label: String, val keepSize: Long,
                     val otherSize: Long, val keepDims: String, val otherDims: String) {
    companion object {
        private fun dims(json: JSONObject, key: String) =
            json.optJSONArray(key)?.let { "${it.optInt(0)} × ${it.optInt(1)}" } ?: ""

        fun from(json: JSONObject) = Duplicate(
            json.getLong("id"), json.getString("keep_path"), json.getString("other_path"), json.optString("label"),
            json.optLong("keep_size"), json.optLong("other_size"), dims(json, "keep_dims"), dims(json, "other_dims"),
        )
    }
}
