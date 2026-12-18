package bzh.v.cleanroom

import android.app.Activity
import android.content.Context
import android.hardware.biometrics.BiometricManager.Authenticators
import android.hardware.biometrics.BiometricPrompt
import android.os.CancellationSignal
import android.os.SystemClock
import android.view.WindowManager
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow

/**
 * The app lock: when on, opening the app (or coming back to it after 30 seconds away) asks for the fingerprint, the
 * face or the phone's PIN, and the app's content is hidden from the recent-apps screen and from screenshots.
 */
object AppLock {
    private const val GRACE_MS = 30_000L
    private var leftAt = 0L
    private val _locked = MutableStateFlow(false)
    val locked: StateFlow<Boolean> = _locked

    private fun prefs(context: Context) = context.getSharedPreferences("security", Context.MODE_PRIVATE)

    fun enabled(context: Context) = prefs(context).getBoolean("lock", false)

    fun setEnabled(activity: Activity, on: Boolean) {
        prefs(activity).edit().putBoolean("lock", on).apply()
        protect(activity)
    }

    /** Hides the window's content from recent apps and screenshots while the lock is on. */
    fun protect(activity: Activity) {
        if (enabled(activity)) activity.window.addFlags(WindowManager.LayoutParams.FLAG_SECURE)
        else activity.window.clearFlags(WindowManager.LayoutParams.FLAG_SECURE)
    }

    /** The app comes to the front: locked if the lock is on and it was away long enough (or never unlocked). */
    fun onStart(context: Context) {
        if (enabled(context) && (leftAt == 0L || SystemClock.elapsedRealtime() - leftAt > GRACE_MS)) _locked.value = true
    }

    fun onStop() {
        if (!_locked.value) leftAt = SystemClock.elapsedRealtime()
    }

    /** Asks for the fingerprint, face or PIN; unlocks on success. */
    fun unlock(activity: Activity, onError: (String) -> Unit) = runCatching { prompt(activity, onError) }
        .onFailure { onError(it.message ?: "The phone cannot ask for your fingerprint or PIN") }

    private fun prompt(activity: Activity, onError: (String) -> Unit) {
        val prompt = BiometricPrompt.Builder(activity)
            .setTitle("Unlock Cleanroom")
            .setAllowedAuthenticators(Authenticators.BIOMETRIC_STRONG or Authenticators.DEVICE_CREDENTIAL)
            .build()
        prompt.authenticate(CancellationSignal(), activity.mainExecutor, object : BiometricPrompt.AuthenticationCallback() {
            override fun onAuthenticationSucceeded(result: BiometricPrompt.AuthenticationResult) {
                leftAt = SystemClock.elapsedRealtime()
                _locked.value = false
            }

            override fun onAuthenticationError(code: Int, message: CharSequence) {
                onError(message.toString())
            }
        })
    }

    /** True when the phone has a fingerprint, face or screen lock the app can ask for. */
    fun available(context: Context): Boolean = runCatching {
        val manager = context.getSystemService(android.hardware.biometrics.BiometricManager::class.java)
        manager.canAuthenticate(Authenticators.BIOMETRIC_STRONG or Authenticators.DEVICE_CREDENTIAL) ==
            android.hardware.biometrics.BiometricManager.BIOMETRIC_SUCCESS
    }.getOrDefault(false)
}
