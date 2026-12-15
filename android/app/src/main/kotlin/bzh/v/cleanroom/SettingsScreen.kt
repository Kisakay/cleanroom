package bzh.v.cleanroom

import android.content.Context
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.padding
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.unit.dp
import org.json.JSONObject

@Composable
fun SettingsScreen(modifier: Modifier, account: JSONObject, onSignedOut: () -> Unit) {
    val context = LocalContext.current
    Column(modifier.fillMaxSize().padding(16.dp), verticalArrangement = Arrangement.spacedBy(10.dp)) {
        Text("Settings", style = MaterialTheme.typography.headlineSmall)
        Text("Server", style = MaterialTheme.typography.titleMedium)
        Text(account.text("url"))
        Text("Signed in as ${account.text("username")}")
        account.text("fingerprint").takeIf { it.isNotEmpty() }?.let {
            Text("Certificate", style = MaterialTheme.typography.titleSmall)
            Text(it, fontFamily = FontFamily.Monospace, style = MaterialTheme.typography.bodySmall)
        }
        Text("This phone signs in with a key of its own (Ed25519 and SLH-DSA, post-quantum), kept in the app's " +
             "private storage. The server's owner can revoke it from the dashboard.",
             style = MaterialTheme.typography.bodySmall)
        OutlinedButton(onClick = {
            runCatching { unwrap(Native.signOut()) }
            BackupWorker.automatic(context, false)
            context.getSharedPreferences("backup", Context.MODE_PRIVATE).edit().clear().apply()
            onSignedOut()
        }) { Text("Unpair this phone") }
    }
}
