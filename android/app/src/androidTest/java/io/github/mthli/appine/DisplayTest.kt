package io.github.mthli.appine

import android.content.ComponentName
import android.content.Context
import android.content.Intent
import android.content.ServiceConnection
import android.graphics.Bitmap
import android.graphics.Color
import android.os.Handler
import android.os.IBinder
import android.os.Looper
import android.os.SystemClock
import android.util.Log
import android.view.PixelCopy
import android.view.View
import android.view.inspector.WindowInspector
import android.widget.Button
import android.widget.TextView
import androidx.core.content.edit
import androidx.preference.SwitchPreferenceCompat
import androidx.test.core.app.ActivityScenario
import androidx.test.ext.junit.runners.AndroidJUnit4
import androidx.test.platform.app.InstrumentationRegistry
import androidx.test.runner.lifecycle.ActivityLifecycleMonitorRegistry
import androidx.test.runner.lifecycle.Stage
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotEquals
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Assume.assumeTrue
import org.junit.Test
import org.junit.runner.RunWith
import java.io.File
import java.io.FileOutputStream
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit

/**
 * End-to-end verification for the experimental Wayland graphical display stack:
 * lazy GLES renderer lifecycle, Settings toggle restart, guest profile setup, and
 * real Wayland client rendering (`weston-simple-shm`, `foot`) via `PixelCopy`.
 */
@RunWith(AndroidJUnit4::class)
class DisplayTest {
    private val instrumentation = InstrumentationRegistry.getInstrumentation()
    private val app: Context = instrumentation.targetContext

    private fun countThreads(name: String): Int =
        File("/proc/self/task").listFiles().orEmpty().count {
            runCatching { File(it, "comm").readText().trim() }.getOrNull() == name
        }

    private fun awaitCondition(description: String, timeoutMs: Long = 30_000, predicate: () -> Boolean) {
        val deadline = SystemClock.uptimeMillis() + timeoutMs
        while (SystemClock.uptimeMillis() < deadline) {
            if (predicate()) return
            SystemClock.sleep(50)
        }
        throw AssertionError("Timed out waiting for: $description")
    }

    private fun awaitThreadsGone(vararg names: String, timeoutMs: Long = 5_000) {
        awaitCondition("threads reclaimed: ${names.joinToString()}", timeoutMs) {
            names.all { countThreads(it) == 0 }
        }
    }

    private fun runGuest(machine: Long, script: String, user: String = "root"): String {
        val console = Native.openConsole(machine, 24, 120)
        try {
            val argv = if (user == "root") {
                arrayOf("sh", "-c", script)
            } else {
                arrayOf("su", "-s", "/bin/sh", user, "-c", script)
            }
            val program = if (user == "root") "/bin/sh" else "/bin/su"
            val pid = Native.spawn(
                machine,
                console,
                program,
                argv,
                arrayOf(
                    "PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin",
                    "HOME=${if (user == "root") "/root" else "/home/$user"}",
                ),
            )
            val output = StringBuilder()
            val buf = ByteArray(4096)
            while (true) {
                val n = Native.read(machine, console, buf)
                if (n <= 0) break
                val s = buf.decodeToString(0, n)
                output.append(s)
                Log.i(TAG, s)
            }
            val status = Native.waitFor(machine, pid)
            assertEquals("Guest command failed ($status):\n$output", 0, status)
            return output.toString()
        } finally {
            Native.closeConsole(machine, console)
        }
    }

    private fun withTempAlpineStore(block: (storePath: String) -> Unit) {
        val dir = File.createTempFile("display-", ".store", app.cacheDir)
        check(dir.delete() && dir.mkdir())
        val tar = File.createTempFile("display-", ".tgz", app.cacheDir)
        try {
            app.assets.open("rootfs.tgz").use { input ->
                tar.outputStream().use(input::copyTo)
            }
            Native.importRootfs(dir.path, tar.path)
            Rootfs.prepareStart(
                context = app,
                store = dir.path,
                distro = Rootfs.Distro.ALPINE,
                gpu = false,
                browserConfiguration = null,
                importing = false,
            )
            block(dir.path)
        } finally {
            dir.deleteRecursively()
            tar.delete()
        }
    }

    private fun findResumedDisplayActivity(): DisplayActivity? {
        var found: DisplayActivity? = null
        instrumentation.runOnMainSync {
            found = ActivityLifecycleMonitorRegistry.getInstance()
                .getActivitiesInStage(Stage.RESUMED)
                .filterIsInstance<DisplayActivity>()
                .firstOrNull()
        }
        return found
    }

    private fun isMainActivityResumed(): Boolean {
        var resumed = false
        instrumentation.runOnMainSync {
            resumed = ActivityLifecycleMonitorRegistry.getInstance()
                .getActivitiesInStage(Stage.RESUMED)
                .any { it is MainActivity }
        }
        return resumed
    }

    private fun captureSurface(activity: DisplayActivity, saveName: String? = null): Bitmap? {
        var w = 0
        var h = 0
        awaitCondition("DisplayActivity SurfaceView has non-zero bounds", 15_000) {
            instrumentation.runOnMainSync {
                w = activity.displaySurfaceView.width
                h = activity.displaySurfaceView.height
            }
            w > 0 && h > 0
        }
        val bitmap = Bitmap.createBitmap(w, h, Bitmap.Config.ARGB_8888)
        val latch = CountDownLatch(1)
        var copyResult = -1
        val handler = Handler(Looper.getMainLooper())
        instrumentation.runOnMainSync {
            val view = activity.displaySurfaceView
            if (!view.holder.surface.isValid) {
                copyResult = PixelCopy.ERROR_SOURCE_INVALID
                latch.countDown()
                return@runOnMainSync
            }
            PixelCopy.request(
                view,
                bitmap,
                { result ->
                    copyResult = result
                    latch.countDown()
                },
                handler,
            )
        }
        assertTrue("PixelCopy timed out", latch.await(10, TimeUnit.SECONDS))
        if (copyResult == PixelCopy.ERROR_SOURCE_NO_DATA || copyResult == PixelCopy.ERROR_SOURCE_INVALID) {
            bitmap.recycle()
            return null
        }
        assertEquals("PixelCopy failed with code $copyResult", PixelCopy.SUCCESS, copyResult)
        if (saveName != null && InstrumentationRegistry.getArguments().getString("saveScreenshots") == "true") {
            val outDir = app.getExternalFilesDir(null) ?: app.cacheDir
            val out = File(outDir, saveName)
            runCatching {
                FileOutputStream(out).use { bitmap.compress(Bitmap.CompressFormat.PNG, 100, it) }
                Log.i(TAG, "Saved screenshot: ${out.path} (${w}x${h})")
            }
        }
        return bitmap
    }

    private fun countNonBlackPixels(bitmap: Bitmap): Pair<Int, Int> {
        val stepX = (bitmap.width / 120).coerceAtLeast(1)
        val stepY = (bitmap.height / 120).coerceAtLeast(1)
        var nonBlack = 0
        val colors = HashSet<Int>()
        var y = 0
        while (y < bitmap.height) {
            var x = 0
            while (x < bitmap.width) {
                val px = bitmap.getPixel(x, y)
                val r = Color.red(px)
                val g = Color.green(px)
                val b = Color.blue(px)
                if (r > 8 || g > 8 || b > 8) {
                    nonBlack++
                    colors.add((r shr 4) shl 8 or ((g shr 4) shl 4) or (b shr 4))
                }
                x += stepX
            }
            y += stepY
        }
        return nonBlack to colors.size
    }

    private fun hasBlueDominantPixels(bitmap: Bitmap): Boolean {
        val stepX = (bitmap.width / 120).coerceAtLeast(1)
        val stepY = (bitmap.height / 120).coerceAtLeast(1)
        var blueCount = 0
        var y = 0
        while (y < bitmap.height) {
            var x = 0
            while (x < bitmap.width) {
                val px = bitmap.getPixel(x, y)
                if (Color.blue(px) > Color.red(px) + 40 && Color.blue(px) > 80) {
                    blueCount++
                }
                x += stepX
            }
            y += stepY
        }
        return blueCount >= 20
    }

    private fun bitmapsDiffer(a: Bitmap, b: Bitmap): Boolean {
        if (a.width != b.width || a.height != b.height) return true
        val stepX = (a.width / 80).coerceAtLeast(1)
        val stepY = (a.height / 80).coerceAtLeast(1)
        var diffs = 0
        var y = 0
        while (y < a.height) {
            var x = 0
            while (x < a.width) {
                if (a.getPixel(x, y) != b.getPixel(x, y)) diffs++
                x += stepX
            }
            y += stepY
        }
        return diffs > 20
    }

    @Test(timeout = 60_000)
    fun disabledByDefault() {
        val prefs = app.getSharedPreferences("settings", Context.MODE_PRIVATE)
        val hadGui = prefs.contains("gui")
        val previous = prefs.getBoolean("gui", false)
        try {
            prefs.edit(commit = true) { remove("gui") }
            assertFalse(Settings.gui(app))
            withTempAlpineStore { store ->
                var machine = 0L
                try {
                    machine = Native.start(store, 1, false, false)
                    assertFalse(Native.hasGui(machine))
                    runGuest(machine, "test ! -e /run/appine/wayland-0", "nobody")
                    assertEquals(0, countThreads("appine-wayland"))
                    assertEquals(0, countThreads("appine-gles"))
                } finally {
                    if (machine != 0L) Native.stop(machine)
                }
            }
        } finally {
            prefs.edit(commit = true) {
                if (hadGui) putBoolean("gui", previous) else remove("gui")
            }
        }
    }

    @Test(timeout = 60_000)
    fun lazyThreadLifecycleAndProfileEnv() {
        withTempAlpineStore { store ->
            var machine = 0L
            try {
                // Seed profile.sh from APK assets into the temporary store.
                app.assets.open("profile.sh").use { input ->
                    Native.writeFile(store, "/etc/profile.d/appine.sh", input.readBytes(), 0b110_100_100, true)
                }
                machine = Native.start(store, 1, false, true)
                assertTrue(Native.hasGui(machine))
                // Compositor worker runs lazily without EGL/GLES thread until a Surface attaches.
                assertTrue("Expected appine-wayland thread", countThreads("appine-wayland") >= 1)
                assertEquals("appine-gles must stay lazy without a Surface", 0, countThreads("appine-gles"))

                // Verify socket permissions and root profile setup.
                val rootOut = runGuest(
                    machine,
                    """
                    set -eu
                    test -S /run/appine/wayland-0
                    test "$(stat -c '%a' /run/appine/wayland-0)" = "666"
                    . /etc/profile.d/appine.sh
                    echo "XDG_RUNTIME_DIR=${'$'}XDG_RUNTIME_DIR"
                    echo "WAYLAND_DISPLAY=${'$'}WAYLAND_DISPLAY"
                    echo "XDG_SESSION_TYPE=${'$'}XDG_SESSION_TYPE"
                    test -L "${'$'}XDG_RUNTIME_DIR/wayland-0"
                    test "$(readlink "${'$'}XDG_RUNTIME_DIR/wayland-0")" = "/run/appine/wayland-0"
                    """.trimIndent(),
                    user = "root",
                )
                assertTrue(rootOut, "XDG_RUNTIME_DIR=/run/user/0" in rootOut)
                assertTrue(rootOut, "WAYLAND_DISPLAY=wayland-0" in rootOut)
                assertTrue(rootOut, "XDG_SESSION_TYPE=wayland" in rootOut)

                // Create UID 1000 user and verify login.sh + profile.sh sets up /run/user/1000 (0700).
                runGuest(machine, "set -eu; adduser -D -u 1000 guiuser", user = "root")
                val loginScript = app.assets.open("login.sh").use { it.readBytes().decodeToString() }
                // Prepare /run/user/1000 the same way login.sh does before su, then source profile.sh as UID 1000.
                val uid1000Out = runGuest(
                    machine,
                    """
                    set -eu
                    mkdir -p /run/user && mkdir -m 0700 /run/user/1000 && chown 1000:1000 /run/user/1000
                    su -s /bin/sh guiuser -c '. /etc/profile.d/appine.sh && test "$(stat -c %a /run/user/1000)" = "700" && test -L /run/user/1000/wayland-0 && echo "UID1000_OK:${'$'}XDG_RUNTIME_DIR:${'$'}WAYLAND_DISPLAY"'
                    """.trimIndent(),
                    user = "root",
                )
                assertTrue("login.sh should prepare /run/user/\$uid", "/run/user/\$uid" in loginScript)
                assertTrue(uid1000Out, "UID1000_OK:/run/user/1000:wayland-0" in uid1000Out)
                assertNull("Unexpected BKL stall", Native.bklStall(machine))
            } finally {
                if (machine != 0L) Native.stop(machine)
            }
            awaitThreadsGone("appine-wayland", "appine-gles")
        }
    }

    private fun withBoundService(initialGui: Boolean, block: (TerminalService) -> Unit) {
        val prefs = app.getSharedPreferences("settings", Context.MODE_PRIVATE)
        val hadGui = prefs.contains("gui")
        val previousGui = prefs.getBoolean("gui", false)
        val previousPrivacy = Settings.privacyMode(app)
        prefs.edit(commit = true) {
            putBoolean("privacy_mode", false)
            putBoolean("gui", initialGui)
        }

        val bound = CountDownLatch(1)
        var service: TerminalService? = null
        val connection = object : ServiceConnection {
            override fun onServiceConnected(name: ComponentName, binder: IBinder) {
                service = (binder as TerminalService.LocalBinder).service
                bound.countDown()
            }

            override fun onServiceDisconnected(name: ComponentName) {
                service = null
            }
        }
        val keepAlive = object : TerminalService.Listener {}
        val intent = Intent(app, TerminalService::class.java)
        app.startForegroundService(intent)
        assertTrue(app.bindService(intent, connection, Context.BIND_AUTO_CREATE))
        try {
            assertTrue("TerminalService failed to bind", bound.await(15, TimeUnit.SECONDS))
            val s = service!!
            instrumentation.runOnMainSync { s.addListener(keepAlive) }
            block(s)
        } finally {
            service?.let { s ->
                instrumentation.runOnMainSync {
                    s.removeListener(keepAlive)
                    s.exitAll()
                }
            }
            runCatching { app.unbindService(connection) }
            prefs.edit(commit = true) {
                putBoolean("privacy_mode", previousPrivacy)
                if (hadGui) putBoolean("gui", previousGui) else remove("gui")
            }
        }
    }

    private fun awaitMachine(
        service: TerminalService,
        previous: Long = 0L,
        timeoutMs: Long = 90_000,
    ): Long {
        var handle = 0L
        awaitCondition("kernel handle != $previous", timeoutMs) {
            instrumentation.runOnMainSync { handle = service.machine }
            handle != 0L && handle != previous
        }
        return handle
    }

    private fun spawnFoot(machine: Long, banner: String, logPath: String): Int {
        val pid = Native.spawn(
            machine,
            -1,
            "/bin/su",
            arrayOf(
                "su", "-s", "/bin/sh", "guiuser", "-c",
                ". /etc/profile.d/appine.sh && exec foot -f 'DejaVu Sans Mono:size=14' sh -c 'printf \"\\033[44;37m  $banner  \\033[0m\\n\"; sleep 60' >$logPath 2>&1",
            ),
            arrayOf("PATH=/usr/local/bin:/usr/bin:/bin", "HOME=/home/guiuser"),
        )
        assertTrue("Failed to spawn foot ($banner)", pid > 0)
        return pid
    }

    private fun awaitFootDisplay(
        service: TerminalService,
        machine: Long,
        logPath: String,
        screenshotName: String,
    ): Pair<DisplayActivity, List<DisplayWindow>> {
        var footAct: DisplayActivity? = null
        try {
            awaitCondition("DisplayActivity auto-opened for foot", 20_000) {
                footAct = findResumedDisplayActivity()
                footAct != null && service.displayWindowCount >= 1
            }
        } catch (e: AssertionError) {
            val log = runCatching { runGuest(machine, "cat $logPath 2>&1", "root") }.getOrDefault("")
            throw AssertionError("${e.message}\nfoot log:\n${log.takeLast(2000)}", e)
        }
        val windows = Native.readDisplayWindows(machine)
        assertEquals(1, windows.size)
        assertEquals("foot", windows[0].appId)
        Log.i(TAG, "foot window: ${windows[0]}")

        awaitCondition("foot rendered visible blue-banner terminal content", 10_000) {
            val bmp = captureSurface(footAct!!, screenshotName) ?: return@awaitCondition false
            val (nonBlack, distinctColors) = countNonBlackPixels(bmp)
            val hasBlue = hasBlueDominantPixels(bmp)
            Log.i(TAG, "foot frame ($screenshotName): nonBlack=$nonBlack, distinctColors=$distinctColors, hasBlue=$hasBlue")
            bmp.recycle()
            nonBlack > 100 && distinctColors >= 2 && hasBlue
        }
        return footAct!! to windows
    }

    @Test(timeout = 180_000)
    fun toggleRestartsKernel() {
        fun findDialogRoot(expectedMessage: String): View? =
            WindowInspector.getGlobalWindowViews().lastOrNull { root ->
                root.findViewById<TextView>(android.R.id.message)?.text?.toString() == expectedMessage
            }

        fun clickDialogButton(expectedMessage: String, buttonId: Int, expectedLabel: String? = null) {
            var dialog: View? = null
            awaitCondition("confirmation dialog ($expectedMessage)") {
                instrumentation.runOnMainSync { dialog = findDialogRoot(expectedMessage) }
                dialog != null
            }
            instrumentation.runOnMainSync {
                val button = dialog!!.findViewById<Button>(buttonId)
                assertNotNull(button)
                if (expectedLabel != null) assertEquals(expectedLabel, button.text.toString())
                button.performClick()
            }
        }

        withBoundService(initialGui = false) { s ->
            fun toggleInSettings(
                expectChecked: Boolean,
                targetValue: Boolean,
                expectedDialogMessage: String,
            ) {
                ActivityScenario.launch<SettingsActivity>(Intent(app, SettingsActivity::class.java)).use { scenario ->
                    fun guiPref(activity: SettingsActivity): SwitchPreferenceCompat {
                        val fragment = activity.supportFragmentManager.findFragmentById(R.id.content) as SettingsFragment
                        return fragment.findPreference("settings_gui")!!
                    }
                    val expectedSummary = app.getString(R.string.gui_summary)
                    awaitCondition("settings_gui preference bound and enabled") {
                        var ready = false
                        scenario.onActivity { activity ->
                            val pref = guiPref(activity)
                            ready = pref.isEnabled && pref.isChecked == expectChecked && pref.summary == expectedSummary
                        }
                        ready
                    }
                    val beforeCancel = awaitMachine(s)
                    scenario.onActivity { activity ->
                        val pref = guiPref(activity)
                        assertFalse(pref.onPreferenceChangeListener!!.onPreferenceChange(pref, targetValue))
                    }
                    clickDialogButton(expectedDialogMessage, android.R.id.button2)
                    awaitCondition("dialog dismissed after cancel") {
                        var open = true
                        instrumentation.runOnMainSync { open = findDialogRoot(expectedDialogMessage) != null }
                        !open
                    }
                    scenario.onActivity { activity ->
                        val pref = guiPref(activity)
                        assertEquals(expectChecked, pref.isChecked)
                        assertEquals(beforeCancel, s.machine)
                        assertEquals(expectChecked, s.gui)
                        assertFalse(pref.onPreferenceChangeListener!!.onPreferenceChange(pref, targetValue))
                    }
                    clickDialogButton(expectedDialogMessage, android.R.id.button1, app.getString(R.string.restart))
                }
            }

            var m0 = awaitMachine(s)
            if (s.gui) {
                instrumentation.runOnMainSync { s.setGui(false) }
                m0 = awaitMachine(s, m0)
            }
            assertFalse(s.gui)
            assertFalse(s.guiAvailable)
            assertFalse(Native.hasGui(m0))
            assertFalse(Diagnostics.environment(app).contains(", Wayland GUI"))
            runGuest(m0, "test ! -e /run/appine/wayland-0", "nobody")

            toggleInSettings(
                expectChecked = false,
                targetValue = true,
                expectedDialogMessage = app.getString(R.string.gui_enable_message),
            )
            val m1 = awaitMachine(s, m0)
            assertNotEquals(m0, m1)
            assertTrue(s.gui)
            assertTrue(s.guiAvailable)
            assertTrue(Native.hasGui(m1))
            assertTrue(Diagnostics.environment(app).contains(", Wayland GUI"))
            runGuest(m1, "test -S /run/appine/wayland-0", "nobody")
            assertEquals("appine-gles must remain lazy until DisplayActivity opens", 0, countThreads("appine-gles"))

            toggleInSettings(
                expectChecked = true,
                targetValue = false,
                expectedDialogMessage = app.getString(R.string.gui_disable_message),
            )
            val m2 = awaitMachine(s, m1)
            assertNotEquals(m1, m2)
            assertFalse(s.gui)
            assertFalse(s.guiAvailable)
            assertFalse(Native.hasGui(m2))
            assertFalse(Diagnostics.environment(app).contains(", Wayland GUI"))
            runGuest(m2, "test ! -e /run/appine/wayland-0", "nobody")
            awaitThreadsGone("appine-wayland", "appine-gles")
        }
    }

    @Test(timeout = 600_000)
    fun alpineWestonSimpleShmAndFootRenderPixels() {
        assumeTrue(InstrumentationRegistry.getArguments().getString("network") == "true")
        withBoundService(initialGui = true) { s ->
            var m = awaitMachine(s)
            if (Rootfs.installed(app) != Rootfs.Distro.ALPINE) {
                val old = m
                instrumentation.runOnMainSync { s.switchTo(Rootfs.Distro.ALPINE) }
                awaitCondition("switched to Alpine with GUI", 90_000) {
                    instrumentation.runOnMainSync { m = s.machine }
                    m != 0L && m != old && Rootfs.installed(app) == Rootfs.Distro.ALPINE && s.guiAvailable
                }
            } else if (!s.guiAvailable) {
                instrumentation.runOnMainSync { s.setGui(true) }
                m = awaitMachine(s, m)
            }
            assertTrue("Expected guiAvailable=true", s.guiAvailable)
            assertTrue("Expected Native.hasGui=true", Native.hasGui(m))

            // Ensure Alpine packages and a UID 1000 user exist.
            runGuest(
                m,
                """
                set -eu
                id guiuser >/dev/null 2>&1 || adduser -D -u 1000 guiuser
                mkdir -p /run/user && mkdir -m 0700 -p /run/user/1000 && chown 1000:1000 /run/user/1000
                if ! command -v weston-simple-shm >/dev/null 2>&1 || ! command -v foot >/dev/null 2>&1; then
                    apk update
                    apk add --no-cache weston-clients foot font-dejavu
                fi
                """.trimIndent(),
                user = "root",
            )

            ActivityScenario.launch<MainActivity>(Intent(app, MainActivity::class.java)).use { mainScenario ->
                awaitCondition("MainActivity resumed", 15_000) { isMainActivityResumed() }

                // ---- 1. weston-simple-shm: auto-open, real GLES pixels, live VSync animation, auto-close ----
                val shmPid = Native.spawn(
                    m,
                    -1,
                    "/bin/su",
                    arrayOf("su", "-s", "/bin/sh", "guiuser", "-c", ". /etc/profile.d/appine.sh && exec weston-simple-shm"),
                    arrayOf("PATH=/usr/local/bin:/usr/bin:/bin", "HOME=/home/guiuser"),
                )
                assertTrue("Failed to spawn weston-simple-shm", shmPid > 0)

                var displayAct: DisplayActivity? = null
                awaitCondition("DisplayActivity auto-opened for weston-simple-shm", 20_000) {
                    displayAct = findResumedDisplayActivity()
                    displayAct != null && s.displayWindowCount >= 1
                }
                val shmAct = displayAct!!
                awaitCondition("appine-gles render thread active", 10_000) { countThreads("appine-gles") >= 1 }
                val shmWindows = Native.readDisplayWindows(m)
                assertEquals(1, shmWindows.size)
                Log.i(TAG, "weston-simple-shm window: ${shmWindows[0]}")

                // Wait for rendered pixels via PixelCopy and verify live animation across VSync frames.
                var frame1: Bitmap? = null
                awaitCondition("weston-simple-shm rendered colorful pixels", 10_000) {
                    val bmp = captureSurface(shmAct, "weston-simple-shm-1.png") ?: return@awaitCondition false
                    val (nonBlack, distinctColors) = countNonBlackPixels(bmp)
                    Log.i(TAG, "weston-simple-shm frame1: nonBlack=$nonBlack, distinctColors=$distinctColors")
                    if (nonBlack > 100 && distinctColors >= 5) {
                        frame1 = bmp
                        true
                    } else {
                        bmp.recycle()
                        false
                    }
                }
                SystemClock.sleep(250)
                var frame2: Bitmap? = null
                awaitCondition("weston-simple-shm second frame captured", 10_000) {
                    frame2 = captureSurface(shmAct, "weston-simple-shm-2.png")
                    frame2 != null
                }
                assertTrue("weston-simple-shm should animate across VSync frames", bitmapsDiffer(frame1!!, frame2!!))
                frame1!!.recycle()
                frame2!!.recycle()

                // Close weston-simple-shm via xdg_toplevel.close (falls back to kill if client ignores close).
                instrumentation.runOnMainSync { Native.displayCloseWindow(m, shmWindows[0].id) }
                try {
                    awaitCondition("DisplayActivity auto-closed after weston-simple-shm exit", 5_000) {
                        s.displayWindowCount == 0 && findResumedDisplayActivity() == null
                    }
                } catch (_: AssertionError) {
                    runGuest(m, "kill $shmPid 2>/dev/null || true", "root")
                    awaitCondition("DisplayActivity auto-closed after weston-simple-shm kill", 10_000) {
                        s.displayWindowCount == 0 && findResumedDisplayActivity() == null
                    }
                }
                Native.waitFor(m, shmPid)
                awaitThreadsGone("appine-gles")

                // ---- 2. foot: real production Wayland client (fractional scale, SSD, keymap mmap, resize) ----
                awaitCondition("MainActivity resumed again after DisplayActivity closed", 15_000) {
                    isMainActivityResumed()
                }
                val footPid = spawnFoot(m, "HELLO APPINE WAYLAND", "/tmp/foot.log")
                val (footAct, footWindows) = awaitFootDisplay(s, m, "/tmp/foot.log", "foot-1.png")

                // Switch back to MainActivity without closing foot; verify foot survives and appine-gles stops.
                instrumentation.runOnMainSync {
                    footAct.startActivity(
                        Intent(app, MainActivity::class.java).addFlags(Intent.FLAG_ACTIVITY_REORDER_TO_FRONT),
                    )
                }
                awaitCondition("Returned to MainActivity with foot still running", 10_000) {
                    isMainActivityResumed() && s.displayWindowCount == 1
                }
                awaitThreadsGone("appine-gles")

                // Re-open DisplayActivity from MainActivity and verify instant redraw.
                mainScenario.onActivity { act ->
                    act.startActivity(
                        Intent(act, DisplayActivity::class.java).addFlags(Intent.FLAG_ACTIVITY_REORDER_TO_FRONT),
                    )
                }
                var footAct2: DisplayActivity? = null
                awaitCondition("DisplayActivity re-opened for running foot", 15_000) {
                    footAct2 = findResumedDisplayActivity()
                    footAct2 != null
                }
                awaitCondition("foot redrew after re-entering DisplayActivity", 10_000) {
                    val bmp = captureSurface(footAct2!!, "foot-2.png") ?: return@awaitCondition false
                    val (nonBlack, _) = countNonBlackPixels(bmp)
                    bmp.recycle()
                    nonBlack > 100
                }

                // Close foot gracefully via xdg_toplevel.close and verify auto-close.
                instrumentation.runOnMainSync { Native.displayCloseWindow(m, footWindows[0].id) }
                awaitCondition("foot exited on xdg_toplevel.close and DisplayActivity closed", 15_000) {
                    s.displayWindowCount == 0 && findResumedDisplayActivity() == null
                }
                Native.waitFor(m, footPid)
                awaitThreadsGone("appine-gles")
                assertNull("Unexpected BKL stall", Native.bklStall(m))
            }
        }
    }

    @Test(timeout = 600_000)
    fun debianFootAndWestonRenderPixels() {
        assumeTrue(InstrumentationRegistry.getArguments().getString("network") == "true")
        assumeTrue(InstrumentationRegistry.getArguments().getString("guiDebian") == "true")

        withBoundService(initialGui = true) { s ->
            var m = awaitMachine(s)
            if (Rootfs.installed(app) != Rootfs.Distro.DEBIAN) {
                val old = m
                instrumentation.runOnMainSync { s.switchTo(Rootfs.Distro.DEBIAN) }
                awaitCondition("switched to Debian 13 with GUI", 240_000) {
                    instrumentation.runOnMainSync { m = s.machine }
                    m != 0L && m != old && Rootfs.installed(app) == Rootfs.Distro.DEBIAN && s.guiAvailable
                }
            } else if (!s.guiAvailable) {
                instrumentation.runOnMainSync { s.setGui(true) }
                m = awaitMachine(s, m)
            }
            assertTrue(s.guiAvailable)

            runGuest(
                m,
                """
                set -eu
                id guiuser >/dev/null 2>&1 || useradd -m -u 1000 -s /bin/bash guiuser
                mkdir -p /run/user && mkdir -m 0700 -p /run/user/1000 && chown 1000:1000 /run/user/1000
                if ! command -v foot >/dev/null 2>&1; then
                    export DEBIAN_FRONTEND=noninteractive
                    apt-get update
                    apt-get install -y --no-install-recommends foot fonts-dejavu-core
                fi
                """.trimIndent(),
                user = "root",
            )

            ActivityScenario.launch<MainActivity>(Intent(app, MainActivity::class.java)).use {
                awaitCondition("MainActivity resumed", 15_000) { isMainActivityResumed() }
                val footPid = spawnFoot(m, "HELLO DEBIAN 13 WAYLAND", "/tmp/foot-deb.log")
                val (_, wins) = awaitFootDisplay(s, m, "/tmp/foot-deb.log", "debian-foot.png")

                instrumentation.runOnMainSync { Native.displayCloseWindow(m, wins[0].id) }
                awaitCondition("Debian foot exited and DisplayActivity closed", 15_000) {
                    s.displayWindowCount == 0 && findResumedDisplayActivity() == null
                }
                Native.waitFor(m, footPid)
                awaitThreadsGone("appine-gles")
                assertNull("Unexpected BKL stall", Native.bklStall(m))
            }
        }
    }

    companion object {
        private const val TAG = "appine-display-test"
    }
}
