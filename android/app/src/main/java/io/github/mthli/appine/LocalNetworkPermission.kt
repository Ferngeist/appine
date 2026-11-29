package io.github.mthli.appine

import android.Manifest
import android.app.Activity
import android.content.Context
import android.content.pm.PackageManager
import android.os.Build
import androidx.activity.result.ActivityResultLauncher
import androidx.core.content.edit

/**
 * Local network access for the guest (Android 17 and later).
 *
 * Android 17 (API 37) blocks an app's traffic to local network addresses unless the runtime
 * permission `ACCESS_LOCAL_NETWORK` is granted, and this app targets 37. The guest's sockets are
 * the app's own host sockets, so one grant covers every program a session runs (ping, ssh, SMB, a
 * LAN package mirror). Releases before 17 grant the same access implicitly through `INTERNET`.
 */
internal object LocalNetworkPermission {
    /** Whether the guest may reach local network addresses now. */
    fun granted(context: Context): Boolean {
        if (Build.VERSION.SDK_INT < 37) return true
        return context.checkSelfPermission(Manifest.permission.ACCESS_LOCAL_NETWORK) ==
            PackageManager.PERMISSION_GRANTED
    }

    /**
     * Asks for the permission once, the first time a page is usable. A dismissed system dialog
     * records the attempt; after a denial the user can grant it again from the app's system
     * settings (Nearby devices). Never asks before Android 17 or when already granted.
     */
    fun request(activity: Activity, request: ActivityResultLauncher<String>) {
        if (Build.VERSION.SDK_INT < 37) return
        if (Privacy.locked(activity) || granted(activity)) return
        val preferences = preferences(activity)
        if (preferences.getBoolean(REQUESTED, false)) return
        preferences.edit { putBoolean(REQUESTED, true) }
        request.launch(Manifest.permission.ACCESS_LOCAL_NETWORK)
    }

    /** The activity preferences that notifications also use (`MainActivity`). */
    private fun preferences(context: Context) =
        context.getSharedPreferences("MainActivity", Context.MODE_PRIVATE)

    private const val REQUESTED = "requested_local_network"
}
