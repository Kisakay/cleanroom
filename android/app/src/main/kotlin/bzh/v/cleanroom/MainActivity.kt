package bzh.v.cleanroom

import android.os.Bundle
import androidx.activity.ComponentActivity
import androidx.activity.compose.setContent
import androidx.activity.enableEdgeToEdge
import androidx.compose.foundation.isSystemInDarkTheme
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.padding
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.Home
import androidx.compose.material.icons.filled.Place
import androidx.compose.material.icons.filled.Refresh
import androidx.compose.material.icons.filled.Settings
import androidx.compose.material.icons.filled.Star
import androidx.compose.material3.Icon
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.NavigationBar
import androidx.compose.material3.NavigationBarItem
import androidx.compose.material3.Scaffold
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.darkColorScheme
import androidx.compose.material3.lightColorScheme
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.collectAsState
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.statusBarsPadding
import androidx.compose.ui.unit.dp
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.vector.ImageVector
import org.json.JSONObject

class MainActivity : ComponentActivity() {
    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        enableEdgeToEdge()
        AppLock.protect(this)
        setContent { CleanroomTheme { Root() } }
    }

    override fun onStart() {
        super.onStart()
        AppLock.onStart(this)
    }

    override fun onStop() {
        super.onStop()
        AppLock.onStop()
    }
}

@Composable
private fun LockScreen() {
    val activity = androidx.compose.ui.platform.LocalContext.current as android.app.Activity
    var problem by remember { mutableStateOf<String?>(null) }
    androidx.compose.runtime.LaunchedEffect(Unit) { AppLock.unlock(activity) { problem = it } }
    androidx.compose.foundation.layout.Column(
        Modifier.fillMaxSize().padding(32.dp),
        verticalArrangement = androidx.compose.foundation.layout.Arrangement.Center,
        horizontalAlignment = androidx.compose.ui.Alignment.CenterHorizontally,
    ) {
        Text("Cleanroom is locked", style = MaterialTheme.typography.headlineSmall)
        problem?.let { Text(it, color = MaterialTheme.colorScheme.error) }
        androidx.compose.material3.Button(onClick = { problem = null; AppLock.unlock(activity) { problem = it } }) {
            Text("Unlock")
        }
    }
}

private val Teal = Color(0xFF0F6B5C)

@Composable
fun CleanroomTheme(content: @Composable () -> Unit) {
    val colors = if (isSystemInDarkTheme()) {
        darkColorScheme(primary = Color(0xFF7FD3C2), secondary = Color(0xFF7FD3C2))
    } else {
        lightColorScheme(primary = Teal, secondary = Teal)
    }
    MaterialTheme(colorScheme = colors) {
        Surface(Modifier.fillMaxSize(), color = MaterialTheme.colorScheme.background, content = content)
    }
}

private enum class Tab(val label: String, val icon: ImageVector) {
    Photos("Photos", Icons.Filled.Home),
    Albums("Albums", Icons.Filled.Star),
    Map("Map", Icons.Filled.Place),
    Backup("Backup", Icons.Filled.Refresh),
    More("More", Icons.Filled.Settings),
}

@Composable
private fun Root() {
    val locked by AppLock.locked.collectAsState()
    if (locked) {
        LockScreen()
        return
    }
    var account by remember { mutableStateOf(Account.current) }
    val paired = account
    if (paired == null) {
        PairScreen(onPaired = { Account.set(it); account = it })
        return
    }
    var tab by rememberSaveable { mutableStateOf(Tab.Photos) }
    // Which photos to blur: asked once the app is paired.
    androidx.compose.runtime.LaunchedEffect(paired) { Blur.reload() }
    val notices = androidx.activity.compose.rememberLauncherForActivityResult(
        androidx.activity.result.contract.ActivityResultContracts.RequestPermission()) {}
    val context = androidx.compose.ui.platform.LocalContext.current
    androidx.compose.runtime.LaunchedEffect(paired) {
        if (android.os.Build.VERSION.SDK_INT >= 33 && context.checkSelfPermission(android.Manifest.permission.POST_NOTIFICATIONS)
            != android.content.pm.PackageManager.PERMISSION_GRANTED) {
            notices.launch(android.Manifest.permission.POST_NOTIFICATIONS)
        }
    }
    val reachable by Connection.reachable.collectAsState()
    val certificateChanged by Connection.certificateChanged.collectAsState()
    Scaffold(topBar = {
        if (!reachable) {
            Surface(color = MaterialTheme.colorScheme.errorContainer) {
                androidx.compose.foundation.layout.Row(
                    Modifier.fillMaxWidth().statusBarsPadding().padding(horizontal = 16.dp, vertical = 8.dp),
                    verticalAlignment = androidx.compose.ui.Alignment.CenterVertically,
                ) {
                    if (certificateChanged) {
                        Text("Your server's certificate has changed, so the app refuses to connect. If you did not " +
                             "change it, someone may be intercepting the connection. If you did, pair again from More.",
                             style = MaterialTheme.typography.bodyMedium, color = MaterialTheme.colorScheme.onErrorContainer)
                    } else {
                        androidx.compose.material3.CircularProgressIndicator(Modifier.size(16.dp), strokeWidth = 2.dp)
                        Text("  Reconnecting to your server…", style = MaterialTheme.typography.bodyMedium,
                             color = MaterialTheme.colorScheme.onErrorContainer)
                    }
                }
            }
        }
    }, bottomBar = {
        NavigationBar {
            Tab.entries.forEach { entry ->
                NavigationBarItem(selected = tab == entry, onClick = { tab = entry },
                                  icon = { Icon(entry.icon, contentDescription = null) }, label = { Text(entry.label) })
            }
        }
    }) { padding ->
        val modifier = Modifier.padding(padding)
        when (tab) {
            Tab.Photos -> PhotosScreen(modifier)
            Tab.Albums -> AlbumsScreen(modifier)
            Tab.Map -> MapScreen(modifier)
            Tab.Backup -> BackupScreen(modifier)
            Tab.More -> SettingsScreen(modifier, paired, onSignedOut = { Account.set(null); account = null })
        }
    }
}

fun JSONObject.text(key: String): String = if (isNull(key)) "" else optString(key)
