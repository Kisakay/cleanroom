package bzh.v.cleanroom

import android.os.Build
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.imePadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.safeDrawingPadding
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.Button
import androidx.compose.material3.Card
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.input.KeyboardType
import androidx.compose.ui.text.input.PasswordVisualTransformation
import androidx.compose.ui.unit.dp
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import org.json.JSONObject

/** Pairing: the server's address, its certificate checked by eye, then an account; the phone gets its own key. */
@Composable
fun PairScreen(onPaired: (JSONObject) -> Unit) {
    val scope = rememberCoroutineScope()
    var url by remember { mutableStateOf("https://") }
    var probed by remember { mutableStateOf<JSONObject?>(null) }
    var username by remember { mutableStateOf("") }
    var password by remember { mutableStateOf("") }
    var totp by remember { mutableStateOf("") }
    var error by remember { mutableStateOf<String?>(null) }
    var busy by remember { mutableStateOf(false) }

    Column(Modifier.fillMaxSize().safeDrawingPadding().imePadding().verticalScroll(rememberScrollState()).padding(24.dp),
           verticalArrangement = Arrangement.spacedBy(14.dp)) {
        Text("Cleanroom", style = MaterialTheme.typography.headlineLarge, color = MaterialTheme.colorScheme.primary)
        Text("Pair this phone with your Cleanroom server. Its photos are then backed up there, and your library is " +
             "a tap away.", style = MaterialTheme.typography.bodyMedium)
        OutlinedTextField(url, { url = it; probed = null }, Modifier.fillMaxWidth(), label = { Text("Server address") },
                          singleLine = true, keyboardOptions = KeyboardOptions(keyboardType = KeyboardType.Uri),
                          enabled = probed == null)
        val found = probed
        if (found == null) {
            Button(enabled = !busy && url.length > 8, onClick = {
                busy = true; error = null
                scope.launch {
                    try {
                        probed = withContext(Dispatchers.IO) { unwrap(Native.probe(url)) as JSONObject }
                    } catch (e: Exception) {
                        error = e.message
                    }
                    busy = false
                }
            }) { Text(if (busy) "Connecting…" else "Connect") }
        } else {
            val fingerprint = found.text("fingerprint")
            Card(Modifier.fillMaxWidth()) {
                Column(Modifier.padding(16.dp), verticalArrangement = Arrangement.spacedBy(6.dp)) {
                    Text("Cleanroom ${found.text("version")}", style = MaterialTheme.typography.titleMedium)
                    if (fingerprint.isEmpty()) {
                        Text("Its certificate is signed by a public authority.")
                    } else {
                        Text("Its certificate is its own. Check that this fingerprint is the one the server shows " +
                             "(\"Certificate SHA-256\"), then go on:")
                        Text(fingerprint, fontFamily = FontFamily.Monospace, style = MaterialTheme.typography.bodySmall)
                    }
                }
            }
            OutlinedTextField(username, { username = it }, Modifier.fillMaxWidth(), label = { Text("Username") },
                              singleLine = true)
            OutlinedTextField(password, { password = it }, Modifier.fillMaxWidth(), label = { Text("Password") },
                              singleLine = true, visualTransformation = PasswordVisualTransformation(),
                              keyboardOptions = KeyboardOptions(keyboardType = KeyboardType.Password))
            OutlinedTextField(totp, { totp = it }, Modifier.fillMaxWidth(),
                              label = { Text("Two-factor code (if enabled)") }, singleLine = true,
                              keyboardOptions = KeyboardOptions(keyboardType = KeyboardType.NumberPassword))
            Button(enabled = !busy && username.isNotBlank() && password.isNotEmpty(), onClick = {
                busy = true; error = null
                scope.launch {
                    try {
                        val device = "${Build.MANUFACTURER} ${Build.MODEL}".trim()
                        val account = withContext(Dispatchers.IO) {
                            unwrap(Native.pair(url, fingerprint, username, password, totp, device)) as JSONObject
                        }
                        password = ""
                        onPaired(account)
                    } catch (e: Exception) {
                        error = e.message
                    }
                    busy = false
                }
            }) { Text(if (busy) "Pairing…" else "Pair this phone") }
            OutlinedButton(onClick = { probed = null }) { Text("Another server") }
        }
        error?.let { Text(it, color = MaterialTheme.colorScheme.error) }
    }
}
