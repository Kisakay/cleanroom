package bzh.v.cleanroom

import androidx.activity.compose.BackHandler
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
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.lazy.grid.GridCells
import androidx.compose.foundation.lazy.grid.LazyVerticalGrid
import androidx.compose.foundation.lazy.grid.items
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.text.input.PasswordVisualTransformation
import androidx.compose.ui.unit.dp
import kotlinx.coroutines.launch
import org.json.JSONObject

@Composable
fun AlbumsScreen(modifier: Modifier) {
    var albums by remember { mutableStateOf<List<Album>?>(null) }
    var error by remember { mutableStateOf<String?>(null) }
    var open by remember { mutableStateOf<Album?>(null) }
    var favourites by remember { mutableStateOf<MediaPage?>(null) }
    var people by remember { mutableStateOf<List<PersonInfo>>(emptyList()) }
    var person by remember { mutableStateOf<PersonInfo?>(null) }
    var naming by remember { mutableStateOf(false) }
    var creating by remember { mutableStateOf(false) }
    var allPeople by remember { mutableStateOf(false) }
    var showFavourites by remember { mutableStateOf(false) }
    var asking by remember { mutableStateOf<Album?>(null) }
    var reload by remember { mutableStateOf(0) }
    val generation by Connection.generation.collectAsState()
    // Again when the server is back after an outage.
    LaunchedEffect(reload, generation) {
        try {
            error = null
            albums = Api.albums()
            favourites = Api.favorites(0, 1)
            people = runCatching { Api.people() }.getOrDefault(emptyList())
        } catch (e: Exception) {
            error = e.message
        }
    }
    val chosenPerson = person
    if (chosenPerson != null) {
        BackHandler { person = null; reload++ }
        androidx.compose.runtime.key(chosenPerson.id) {
            PhotoGrid(modifier, load = { offset -> Api.personPhotos(chosenPerson, offset, 300) }, header = {
                Row(Modifier.fillMaxWidth().padding(8.dp), verticalAlignment = Alignment.CenterVertically) {
                    TextButton(onClick = { person = null; reload++ }) { Text("← Albums") }
                    Text(chosenPerson.label, Modifier.weight(1f), style = MaterialTheme.typography.titleLarge)
                    TextButton(onClick = { naming = true }) { Text("Name") }
                }
            })
        }
        if (naming) NameDialog(chosenPerson.name ?: "", onDone = { name ->
            naming = false
            if (name != null) person = chosenPerson.copy(name = name)
        }, save = { name -> Api.renamePerson(chosenPerson, name) })
        return
    }
    if (allPeople) {
        BackHandler { allPeople = false }
        PeopleGrid(modifier, people, onBack = { allPeople = false }, onOpen = { person = it })
        return
    }
    if (showFavourites) {
        BackHandler { showFavourites = false; reload++ }
        PhotoGrid(modifier, load = { offset -> Api.favorites(offset, 300) }, header = {
            Row(Modifier.fillMaxWidth().padding(16.dp), verticalAlignment = Alignment.CenterVertically) {
                TextButton(onClick = { showFavourites = false; reload++ }) { Text("← Albums") }
                Text("Favourites", style = MaterialTheme.typography.titleLarge)
            }
        })
        return
    }
    val shown = open
    if (shown != null) {
        BackHandler { open = null }
        val context = androidx.compose.ui.platform.LocalContext.current
        val scope = androidx.compose.runtime.rememberCoroutineScope()
        var sorting by remember { mutableStateOf(false) }
        var note by remember { mutableStateOf<String?>(null) }
        // A new order reloads the grid from the start.
        androidx.compose.runtime.key(shown.id, shown.sort) {
            PhotoGrid(modifier, album = shown, load = { offset -> Api.albumItems(shown.id, offset, 300) }, header = {
                Column {
                    Row(Modifier.fillMaxWidth().padding(start = 8.dp, top = 8.dp, end = 8.dp), verticalAlignment = Alignment.CenterVertically) {
                        TextButton(onClick = { open = null }) { Text("← Albums") }
                        Text(shown.name, Modifier.weight(1f), style = MaterialTheme.typography.titleLarge)
                        Box {
                            TextButton(onClick = { sorting = true }) {
                                Text(Album.SORTS.firstOrNull { it.first == shown.sort }?.second ?: "Sort")
                            }
                            androidx.compose.material3.DropdownMenu(sorting, onDismissRequest = { sorting = false }) {
                                Album.SORTS.forEach { (value, label) ->
                                    androidx.compose.material3.DropdownMenuItem(text = { Text(label) }, onClick = {
                                        sorting = false
                                        scope.launch {
                                            runCatching { Api.setAlbumSort(shown, value) }
                                                .onSuccess { open = shown.copy(sort = value) }
                                                .onFailure { note = it.message }
                                        }
                                    })
                                }
                            }
                        }
                    }
                    Row(Modifier.padding(horizontal = 8.dp), verticalAlignment = Alignment.CenterVertically) {
                        TextButton(onClick = {
                            scope.launch {
                                note = runCatching { Api.allAlbumItems(shown.id) }.fold({ items ->
                                    Downloads.save(context, items)
                                    "Saving ${items.size} items to the phone (Pictures/Cleanroom)…"
                                }, { it.message })
                            }
                        }) { Text("Save the album to the phone") }
                    }
                    note?.let { Text(it, Modifier.padding(horizontal = 16.dp), style = MaterialTheme.typography.bodySmall) }
                    AlbumActions(shown, onLocked = { open = null; reload++ })
                }
            })
        }
        return
    }
    Column(modifier.fillMaxSize()) {
        Row(Modifier.fillMaxWidth().padding(start = 16.dp, end = 8.dp, top = 8.dp), verticalAlignment = Alignment.CenterVertically) {
            Text("Albums", Modifier.weight(1f), style = MaterialTheme.typography.headlineSmall)
            TextButton(onClick = { creating = true }) { Text("+ New album") }
        }
        if (people.isNotEmpty()) {
            Row(Modifier.fillMaxWidth().padding(start = 16.dp, end = 8.dp), verticalAlignment = Alignment.CenterVertically) {
                Text("People", Modifier.weight(1f), style = MaterialTheme.typography.titleSmall)
                TextButton(onClick = { allPeople = true }) { Text("See all ${people.size}") }
            }
            androidx.compose.foundation.lazy.LazyRow(contentPadding = PaddingValues(horizontal = 12.dp, vertical = 8.dp),
                                                     horizontalArrangement = Arrangement.spacedBy(12.dp)) {
                items(people.size) { i ->
                    val each = people[i]
                    Column(Modifier.width(76.dp).clickable { person = each }, horizontalAlignment = Alignment.CenterHorizontally) {
                        RemoteImage(each.face ?: "", Modifier.size(68.dp).clip(androidx.compose.foundation.shape.CircleShape))
                        Text(each.label, style = MaterialTheme.typography.labelMedium, maxLines = 1)
                        Text("${each.photos}", style = MaterialTheme.typography.labelSmall)
                    }
                }
            }
        }
        error?.let { Text(it, Modifier.padding(16.dp), color = MaterialTheme.colorScheme.error) }
        LazyVerticalGrid(GridCells.Adaptive(150.dp), contentPadding = PaddingValues(12.dp),
                         horizontalArrangement = Arrangement.spacedBy(12.dp), verticalArrangement = Arrangement.spacedBy(12.dp)) {
            favourites?.let { page ->
                item(key = "favourites") {
                    Column(Modifier.clickable { showFavourites = true }) {
                        Box(Modifier.fillMaxWidth().aspectRatio(1f).clip(RoundedCornerShape(12.dp))) {
                            RemoteImage(page.items.firstOrNull()?.thumbnail ?: "", Modifier.fillMaxSize())
                            Text("♥", Modifier.align(Alignment.TopEnd).padding(8.dp), color = androidx.compose.ui.graphics.Color.White,
                                 style = MaterialTheme.typography.headlineSmall)
                        }
                        Text("Favourites", style = MaterialTheme.typography.titleSmall)
                        Text("${page.total} items", style = MaterialTheme.typography.bodySmall)
                    }
                }
            }
            items(albums.orEmpty(), key = { it.id }) { album ->
                Column(Modifier.clickable { if (album.locked) asking = album else open = album }) {
                    Box(Modifier.fillMaxWidth().aspectRatio(1f).clip(RoundedCornerShape(12.dp))) {
                        album.cover?.let { RemoteImage("/api/v1/thumbnail?path=${encode(it)}", Modifier.fillMaxSize()) }
                            ?: RemoteImage("", Modifier.fillMaxSize())
                        if (album.locked) Text("🔒", Modifier.align(Alignment.Center), style = MaterialTheme.typography.headlineLarge)
                    }
                    Text(album.name, style = MaterialTheme.typography.titleSmall)
                    Text("${album.count} items", style = MaterialTheme.typography.bodySmall)
                }
            }
        }
    }
    if (creating) NameDialog("", title = "New album", onDone = { creating = false; if (it != null) reload++ },
                             save = { name -> Api.createAlbum(name) })
    asking?.let { album -> UnlockDialog(album, onOpened = { asking = null; open = it; reload++ }, onDismiss = { asking = null }) }
}

@Composable
private fun UnlockDialog(album: Album, onOpened: (Album) -> Unit, onDismiss: () -> Unit) {
    val scope = rememberCoroutineScope()
    var password by remember { mutableStateOf("") }
    var error by remember { mutableStateOf<String?>(null) }
    AlertDialog(onDismissRequest = onDismiss, title = { Text("“${album.name}” is locked") }, text = {
        Column(verticalArrangement = Arrangement.spacedBy(8.dp)) {
            OutlinedTextField(password, { password = it }, label = { Text("Album password") }, singleLine = true,
                              visualTransformation = PasswordVisualTransformation())
            error?.let { Text(it, color = MaterialTheme.colorScheme.error) }
        }
    }, confirmButton = {
        TextButton(onClick = {
            scope.launch {
                try {
                    Api.post("/api/v1/albums/${album.id}/unlock", JSONObject().put("password", password))
                    onOpened(album)
                } catch (e: Exception) {
                    error = e.message
                }
            }
        }) { Text("Unlock") }
    }, dismissButton = { TextButton(onClick = onDismiss) { Text("Cancel") } })
}

/** Asks for a name, saves it, and says if that failed. */
@Composable
private fun NameDialog(initial: String, title: String = "Name", onDone: (String?) -> Unit, save: suspend (String) -> Unit) {
    val scope = rememberCoroutineScope()
    var name by remember { mutableStateOf(initial) }
    var error by remember { mutableStateOf<String?>(null) }
    AlertDialog(onDismissRequest = { onDone(null) }, title = { Text(title) }, text = {
        Column(verticalArrangement = Arrangement.spacedBy(8.dp)) {
            OutlinedTextField(name, { name = it }, singleLine = true)
            error?.let { Text(it, color = MaterialTheme.colorScheme.error) }
        }
    }, confirmButton = {
        TextButton(enabled = name.isNotBlank(), onClick = {
            scope.launch {
                runCatching { save(name.trim()) }.onSuccess { onDone(name.trim()) }.onFailure { error = it.message }
            }
        }) { Text("Save") }
    }, dismissButton = { TextButton(onClick = { onDone(null) }) { Text("Cancel") } })
}

/** An album's password and share link. */
@Composable
private fun AlbumActions(album: Album, onLocked: () -> Unit) {
    val scope = rememberCoroutineScope()
    val context = androidx.compose.ui.platform.LocalContext.current
    var asking by remember { mutableStateOf<String?>(null) }
    var input by remember { mutableStateOf("") }
    var note by remember { mutableStateOf<String?>(null) }
    Row(Modifier.padding(horizontal = 8.dp), horizontalArrangement = Arrangement.spacedBy(4.dp)) {
        TextButton(onClick = { input = ""; asking = "share" }) { Text("Share link") }
        if (album.locked) {
            TextButton(onClick = { scope.launch { runCatching { Api.lockAlbum(album) }; onLocked() } }) { Text("Lock now") }
            TextButton(onClick = {
                scope.launch { runCatching { Api.setAlbumPassword(album, null) }.fold({ note = "Password removed." }, { note = it.message }) }
            }) { Text("Remove password") }
        } else {
            TextButton(onClick = { input = ""; asking = "password" }) { Text("Lock with a password") }
        }
    }
    note?.let { Text(it, Modifier.padding(horizontal = 16.dp), style = MaterialTheme.typography.bodySmall) }
    asking?.let { what ->
        AlertDialog(onDismissRequest = { asking = null },
                    title = { Text(if (what == "share") "Share “${album.name}”" else "Lock “${album.name}”") }, text = {
            Column(verticalArrangement = Arrangement.spacedBy(8.dp)) {
                Text(if (what == "share") "A read-only link, valid 7 days. Optional password:"
                     else "Its photos then disappear from everywhere else until it is unlocked (at least 4 characters).",
                     style = MaterialTheme.typography.bodySmall)
                OutlinedTextField(input, { input = it }, singleLine = true, visualTransformation = PasswordVisualTransformation(),
                                  label = { Text("Password") })
            }
        }, confirmButton = {
            TextButton(onClick = {
                val password = input
                asking = null
                scope.launch {
                    if (what == "share") {
                        runCatching { Api.share(album, 7, password) }.onSuccess { token ->
                            val url = "${Account.current?.text("url")}/s/$token"
                            val send = android.content.Intent(android.content.Intent.ACTION_SEND)
                                .setType("text/plain").putExtra(android.content.Intent.EXTRA_TEXT, url)
                            context.startActivity(android.content.Intent.createChooser(send, "Share ${album.name}"))
                            note = "Link: $url (it works where the server can be reached)."
                        }.onFailure { note = it.message }
                    } else {
                        runCatching { Api.setAlbumPassword(album, password) }
                            .fold({ note = "Locked with a password: it stays open on this phone for 15 minutes." }, { note = it.message })
                    }
                }
            }) { Text(if (what == "share") "Create the link" else "Lock") }
        }, dismissButton = { TextButton(onClick = { asking = null }) { Text("Cancel") } })
    }
}

/** Every person recognised, full screen, the most photographed first; a search box finds one by name. */
@Composable
private fun PeopleGrid(modifier: Modifier, people: List<PersonInfo>, onBack: () -> Unit, onOpen: (PersonInfo) -> Unit) {
    var filter by remember { mutableStateOf("") }
    val shown = people.filter { filter.isBlank() || it.label.contains(filter.trim(), ignoreCase = true) }
        .sortedWith(compareBy<PersonInfo> { it.name == null }.thenByDescending { it.photos })
    Column(modifier.fillMaxSize()) {
        Row(Modifier.fillMaxWidth().padding(8.dp), verticalAlignment = Alignment.CenterVertically) {
            TextButton(onClick = onBack) { Text("← Albums") }
            Text("People", style = MaterialTheme.typography.titleLarge)
        }
        OutlinedTextField(filter, { filter = it }, Modifier.fillMaxWidth().padding(horizontal = 12.dp),
                          placeholder = { Text("Find someone by name") }, singleLine = true)
        LazyVerticalGrid(GridCells.Adaptive(104.dp), contentPadding = PaddingValues(12.dp),
                         horizontalArrangement = Arrangement.spacedBy(12.dp), verticalArrangement = Arrangement.spacedBy(16.dp)) {
            items(shown, key = { it.id }) { each ->
                Column(Modifier.clickable { onOpen(each) }, horizontalAlignment = Alignment.CenterHorizontally) {
                    RemoteImage(each.face ?: "", Modifier.fillMaxWidth().aspectRatio(1f)
                        .clip(androidx.compose.foundation.shape.CircleShape))
                    Text(each.label, style = MaterialTheme.typography.titleSmall, maxLines = 1)
                    Text("${each.photos} photos", style = MaterialTheme.typography.bodySmall)
                }
            }
        }
    }
}
