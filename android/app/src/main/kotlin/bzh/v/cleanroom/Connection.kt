package bzh.v.cleanroom

import android.content.Context
import android.net.ConnectivityManager
import android.net.Network
import android.util.Log
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.launch

/**
 * Whether the server answers, and getting it back by itself: on each change of network the old connections are
 * dropped; while the server is out of reach it is asked again, every 5 seconds at first, then up to every minute;
 * when it answers again, [generation] moves on so screens and pictures that failed load again, and a backup cut
 * short by the outage is resumed.
 */
object Connection {
    private val scope = CoroutineScope(SupervisorJob() + Dispatchers.IO)
    private var probing: Job? = null
    private lateinit var app: Context

    private val _reachable = MutableStateFlow(true)
    /** False while the server cannot be reached. */
    val reachable: StateFlow<Boolean> = _reachable

    private val _certificateChanged = MutableStateFlow(false)
    /** True when the server shows another certificate than the one paired: refused, and said loudly. */
    val certificateChanged: StateFlow<Boolean> = _certificateChanged

    private val _generation = MutableStateFlow(0)
    /** Moves on each time the server is back: what failed may be tried again. */
    val generation: StateFlow<Int> = _generation

    fun start(context: Context) {
        app = context.applicationContext
        val manager = app.getSystemService(ConnectivityManager::class.java)
        manager.registerDefaultNetworkCallback(object : ConnectivityManager.NetworkCallback() {
            override fun onAvailable(network: Network) {
                // Connections of the previous network would hang: start afresh, then check the server.
                runCatching { Native.reset() }
                probeNow()
            }

            override fun onLost(network: Network) {
                lost()
            }
        })
    }

    /** A request could not reach the server (`error` says why, when known). */
    fun lost(error: Throwable? = null) {
        if (Account.current == null) return
        if (error != null && certificateChanged(error)) _certificateChanged.value = true
        _reachable.value = false
        if (probing?.isActive != true) probing = scope.launch { probe() }
    }

    /** A request reached the server. */
    fun reached() {
        if (!_reachable.value) back()
    }

    private fun probeNow() {
        if (Account.current == null) return
        probing?.cancel()
        probing = scope.launch { probe() }
    }

    private suspend fun probe() {
        var wait = 5_000L
        while (true) {
            val answer = runCatching { unwrap(Native.call("GET", "/api/v1/health", "")) }
            _certificateChanged.value = answer.exceptionOrNull()?.let(::certificateChanged) == true
            if (answer.isSuccess) {
                if (!_reachable.value) back()
                return
            }
            _reachable.value = false
            delay(wait)
            wait = (wait * 2).coerceAtMost(60_000L)
        }
    }

    private fun back() {
        Log.i("Cleanroom", "The server answers again")
        _reachable.value = true
        _generation.value++
        BackupWorker.resume(app)
    }
}

/** True when the connection was refused because the server's certificate is not the one paired. */
fun certificateChanged(e: Throwable): Boolean = e.message?.contains("certificate changed") == true

/** True when an error means the server could not be reached (rather than refused). */
fun unreachable(e: Throwable): Boolean =
    e is ServerError && (e.message?.contains("cannot reach") == true || e.message?.contains("timed out") == true)
