package io.github.mthli.appine

import android.content.ComponentName
import android.content.Intent
import android.content.ServiceConnection
import android.graphics.Color
import android.graphics.drawable.GradientDrawable
import android.os.Bundle
import android.os.Handler
import android.os.IBinder
import android.os.Looper
import android.os.SystemClock
import android.util.TypedValue
import android.view.Choreographer
import android.view.Gravity
import android.view.HapticFeedbackConstants
import android.view.Surface
import android.view.SurfaceHolder
import android.view.SurfaceView
import android.view.View
import android.view.ViewGroup
import android.view.inputmethod.InputMethodManager
import android.widget.FrameLayout
import android.widget.LinearLayout
import android.widget.TextView
import android.widget.Toast
import androidx.core.view.ViewCompat
import androidx.core.view.WindowCompat
import androidx.core.view.WindowInsetsCompat
import androidx.core.view.updatePadding
import androidx.fragment.app.FragmentActivity
import com.google.android.material.color.DynamicColors

/**
 * Fullscreen Wayland graphical display host.
 *
 * Extends [FragmentActivity] so [Privacy] automatically enforces `FLAG_SECURE` and the locked-page
 * shield; additionally sets [SurfaceView.setSecure] before surface creation and pauses VSync frame
 * callbacks, input, and IME whenever backgrounded or locked. Guest Wayland clients live inside
 * [TerminalService] and survive activity switches, screen rotation, and backgrounding intact.
 */
class DisplayActivity : FragmentActivity(), TerminalService.Listener, Privacy.Listener {

    private lateinit var root: FrameLayout
    private lateinit var contentColumn: LinearLayout
    private lateinit var surfaceContainer: FrameLayout
    private lateinit var surfaceView: SurfaceView
    private lateinit var inputView: DisplayInputView
    private lateinit var extraKeysView: DisplayExtraKeysView
    private lateinit var toolbar: LinearLayout
    private lateinit var toolbarActions: LinearLayout
    private lateinit var touchModeButton: TextView
    private lateinit var keyboardButton: TextView
    private lateinit var toggleButton: TextView
    private lateinit var closeButton: TextView

    /** Exposed for instrumentation verification. */
    internal val displaySurfaceView: SurfaceView get() = surfaceView
    internal val displayInputView: DisplayInputView get() = inputView
    internal val displayExtraKeysView: DisplayExtraKeysView get() = extraKeysView

    private val main = Handler(Looper.getMainLooper())
    private var service: TerminalService? = null
    private var bound = false
    private var resumed = false
    private var activeSurface: Surface? = null
    private var surfaceWidth = 0
    private var surfaceHeight = 0
    private var attachedMachine = 0L
    private var vsyncPosted = false
    private var toolbarExpanded = true
    private var appliedSecure = false
    private var directTouch = false
    private var imeVisible = false
    private var lastUserTouchMs = 0L
    private var noticeToast: Toast? = null

    private val privacyListener: () -> Unit = {
        main.post {
            if (isFinishing || isDestroyed) return@post
            val wantSecure = Settings.privacyMode(this)
            if (wantSecure != appliedSecure) recreateSurfaceView(wantSecure)
            if (Privacy.locked(this)) {
                inputView.resetInput()
                extraKeysView.clearAll()
                hideSoftKeyboard()
                extraKeysView.visibility = View.GONE
                detachSurface()
            } else {
                attachSurfaceIfReady()
                scheduleVsync()
            }
        }
    }

    private val fadeToolbar = Runnable {
        toolbar.animate().alpha(TOOLBAR_IDLE_ALPHA).setDuration(TOOLBAR_FADE_MS).start()
    }

    private val frameCallback = Choreographer.FrameCallback { frameTimeNanos ->
        vsyncPosted = false
        val m = attachedMachine
        if (!resumed || m == 0L || Privacy.locked(this)) return@FrameCallback
        Native.displayVsync(m, frameTimeNanos / 1_000_000L)
    }

    private val surfaceCallback = object : SurfaceHolder.Callback {
        override fun surfaceCreated(holder: SurfaceHolder) {
            activeSurface = holder.surface
        }

        override fun surfaceChanged(holder: SurfaceHolder, format: Int, width: Int, height: Int) {
            activeSurface = holder.surface
            surfaceWidth = width
            surfaceHeight = height
            attachSurfaceIfReady()
        }

        override fun surfaceDestroyed(holder: SurfaceHolder) {
            // Release ANativeWindow and EGLSurface synchronously before SurfaceFlinger reclaims them.
            detachSurface()
            activeSurface = null
            surfaceWidth = 0
            surfaceHeight = 0
        }
    }

    private val connection = object : ServiceConnection {
        override fun onServiceConnected(name: ComponentName, binder: IBinder) {
            val s = (binder as TerminalService.LocalBinder).service
            service = s
            s.addListener(this@DisplayActivity)
            if (s.machine == 0L || !s.guiAvailable || s.displayWindowCount <= 0) {
                finish()
                return
            }
            updateToolbarState()
            attachSurfaceIfReady()
        }

        override fun onServiceDisconnected(name: ComponentName) {
            inputView.resetInput()
            detachSurface()
            service = null
        }
    }

    override fun onCreate(savedInstanceState: Bundle?) {
        DynamicColors.applyToActivityIfAvailable(this)
        super.onCreate(savedInstanceState)
        WindowCompat.setDecorFitsSystemWindows(window, false)
        WindowCompat.getInsetsController(window, window.decorView).apply {
            isAppearanceLightStatusBars = false
            isAppearanceLightNavigationBars = false
        }

        directTouch = Settings.displayDirectTouch(this)

        root = FrameLayout(this).apply {
            setBackgroundColor(Color.BLACK)
        }
        contentColumn = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            setBackgroundColor(Color.BLACK)
        }
        surfaceContainer = FrameLayout(this).apply {
            setBackgroundColor(Color.BLACK)
        }
        contentColumn.addView(
            surfaceContainer,
            LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT,
                0,
                1f,
            ),
        )

        installSurfaceView(Settings.privacyMode(this))

        inputView = DisplayInputView(
            this,
            object : DisplayInputView.Host {
                override fun machineHandle(): Long = service?.machine ?: 0L
                override fun isLocked(): Boolean = Privacy.locked(this@DisplayActivity)
                override fun isDirectTouch(): Boolean = directTouch
                override fun extraModsMask(): Int = extraKeysView.modsMask()
                override fun consumeExtraMods() = extraKeysView.modifiersUsed()
                override fun onUserTouchInteraction() {
                    lastUserTouchMs = SystemClock.uptimeMillis()
                }
            },
        )
        surfaceContainer.addView(
            inputView,
            FrameLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT,
                ViewGroup.LayoutParams.MATCH_PARENT,
            ),
        )

        extraKeysView = DisplayExtraKeysView(
            this,
            object : DisplayExtraKeysView.Target {
                override fun key(linuxKeycode: Int) = inputView.sendExtraKey(linuxKeycode)
                override fun modifiersChanged(modsMask: Int) = inputView.syncExtraModifiers(modsMask)
                override fun notice(text: String) = showNotice(text)
            },
        ).apply {
            visibility = View.GONE
        }
        contentColumn.addView(
            extraKeysView,
            LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT,
                ViewGroup.LayoutParams.WRAP_CONTENT,
            ),
        )

        root.addView(
            contentColumn,
            FrameLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT,
                ViewGroup.LayoutParams.MATCH_PARENT,
            ),
        )

        toolbar = buildToolbar()
        root.addView(
            toolbar,
            FrameLayout.LayoutParams(
                ViewGroup.LayoutParams.WRAP_CONTENT,
                ViewGroup.LayoutParams.WRAP_CONTENT,
                Gravity.TOP or Gravity.END,
            ).apply {
                val margin = dp(TOOLBAR_MARGIN_DP)
                setMargins(margin, margin, margin, margin)
            },
        )

        ViewCompat.setOnApplyWindowInsetsListener(root) { _, insets ->
            val bars = insets.getInsets(
                WindowInsetsCompat.Type.systemBars() or
                    WindowInsetsCompat.Type.displayCutout() or
                    WindowInsetsCompat.Type.ime(),
            )
            contentColumn.updatePadding(bars.left, bars.top, bars.right, bars.bottom)

            val chrome = insets.getInsets(
                WindowInsetsCompat.Type.systemBars() or
                    WindowInsetsCompat.Type.displayCutout(),
            )
            val margin = dp(TOOLBAR_MARGIN_DP)
            (toolbar.layoutParams as FrameLayout.LayoutParams).setMargins(
                chrome.left + margin,
                chrome.top + margin,
                chrome.right + margin,
                chrome.bottom + margin,
            )
            toolbar.requestLayout()

            imeVisible = insets.isVisible(WindowInsetsCompat.Type.ime())
            extraKeysView.visibility =
                if (imeVisible && !Privacy.locked(this)) View.VISIBLE else View.GONE
            if (!imeVisible) {
                extraKeysView.cancelPresses()
            }
            WindowInsetsCompat.CONSUMED
        }

        setContentView(root)
        inputView.requestFocus()
        Privacy.addListener(privacyListener)
        updateTouchModeButton()
        scheduleToolbarFade()
    }

    override fun onStart() {
        super.onStart()
        val intent = Intent(this, TerminalService::class.java)
        startForegroundService(intent)
        bound = bindService(intent, connection, BIND_AUTO_CREATE)
    }

    override fun onResume() {
        super.onResume()
        resumed = true
        inputView.requestFocus()
        attachSurfaceIfReady()
        scheduleVsync()
    }

    override fun onPause() {
        resumed = false
        cancelVsync()
        inputView.resetInput()
        extraKeysView.cancelPresses()
        super.onPause()
    }

    override fun onStop() {
        cancelVsync()
        inputView.resetInput()
        extraKeysView.clearAll()
        detachSurface()
        service?.removeListener(this)
        if (bound) {
            unbindService(connection)
            bound = false
        }
        service = null
        super.onStop()
    }

    override fun onDestroy() {
        main.removeCallbacks(fadeToolbar)
        noticeToast?.cancel()
        noticeToast = null
        Privacy.removeListener(privacyListener)
        detachSurface()
        super.onDestroy()
    }

    // ---- Privacy.Listener ----

    override fun onPrivacyUnlocked() {
        inputView.requestFocus()
        attachSurfaceIfReady()
        scheduleVsync()
    }

    // ---- TerminalService.Listener ----

    override fun onDisplayWindowsChanged(count: Int, activeId: Long, openedFirst: Boolean) {
        updateToolbarState()
        if (count <= 0 && !isFinishing) {
            detachSurface()
            finish()
        }
    }

    override fun onDisplayFrameRequested() {
        scheduleVsync()
    }

    override fun onDisplayImeState(active: Boolean) {
        if (!resumed || Privacy.locked(this)) return
        if (active && !imeVisible && SystemClock.uptimeMillis() - lastUserTouchMs <= AUTO_IME_WINDOW_MS) {
            showSoftKeyboard()
        }
    }

    override fun onRestarting() {
        inputView.resetInput()
        detachSurface()
        finish()
    }

    override fun onExitAll() {
        inputView.resetInput()
        detachSurface()
        finish()
    }

    // ---- Surface & VSync ----

    private fun installSurfaceView(secure: Boolean) {
        appliedSecure = secure
        surfaceView = SurfaceView(this).apply {
            setSecure(secure)
            holder.addCallback(surfaceCallback)
        }
        surfaceContainer.addView(
            surfaceView,
            0,
            FrameLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT,
                ViewGroup.LayoutParams.MATCH_PARENT,
            ),
        )
    }

    private fun recreateSurfaceView(secure: Boolean) {
        detachSurface()
        surfaceView.holder.removeCallback(surfaceCallback)
        surfaceContainer.removeView(surfaceView)
        activeSurface = null
        surfaceWidth = 0
        surfaceHeight = 0
        installSurfaceView(secure)
    }

    private fun attachSurfaceIfReady() {
        if (Privacy.locked(this)) return
        val s = service ?: return
        val m = s.machine
        val surface = activeSurface ?: return
        if (m == 0L || !s.guiAvailable || surfaceWidth <= 0 || surfaceHeight <= 0 || !surface.isValid) {
            return
        }
        if (attachedMachine != 0L && attachedMachine != m) {
            Native.displayDetachSurface(attachedMachine)
            attachedMachine = 0L
        }
        attachedMachine = m
        Native.displaySetCursorVisible(m, !directTouch)
        Native.displayAttachSurface(
            m,
            surface,
            surfaceWidth,
            surfaceHeight,
            resources.displayMetrics.density,
            AUTO_SCALE_OVERRIDE,
        )
        scheduleVsync()
    }

    private fun detachSurface() {
        cancelVsync()
        val m = attachedMachine
        if (m != 0L) {
            attachedMachine = 0L
            Native.displayDetachSurface(m)
        }
    }

    private fun scheduleVsync() {
        if (vsyncPosted || !resumed || attachedMachine == 0L || Privacy.locked(this)) return
        vsyncPosted = true
        Choreographer.getInstance().postFrameCallback(frameCallback)
    }

    private fun cancelVsync() {
        if (!vsyncPosted) return
        Choreographer.getInstance().removeFrameCallback(frameCallback)
        vsyncPosted = false
    }

    // ---- Soft keyboard ----

    internal fun showSoftKeyboard() {
        if (Privacy.locked(this)) return
        inputView.requestFocus()
        WindowCompat.getInsetsController(window, inputView).show(WindowInsetsCompat.Type.ime())
        getSystemService(InputMethodManager::class.java)?.showSoftInput(inputView, 0)
    }

    internal fun hideSoftKeyboard() {
        WindowCompat.getInsetsController(window, inputView).hide(WindowInsetsCompat.Type.ime())
        getSystemService(InputMethodManager::class.java)
            ?.hideSoftInputFromWindow(inputView.windowToken, 0)
    }

    private fun toggleSoftKeyboard() {
        if (imeVisible) {
            hideSoftKeyboard()
        } else {
            showSoftKeyboard()
        }
    }

    private fun toggleTouchMode() {
        directTouch = !directTouch
        Settings.setDisplayDirectTouch(this, directTouch)
        inputView.resetInput()
        val m = service?.machine ?: 0L
        if (m != 0L) {
            Native.displaySetCursorVisible(m, !directTouch)
        }
        updateTouchModeButton()
        showNotice(
            getString(
                if (directTouch) R.string.display_mode_direct_touch else R.string.display_mode_touchpad,
            ),
        )
    }

    private fun updateTouchModeButton() {
        touchModeButton.text = if (directTouch) "◎" else "↖"
        val desc = getString(
            if (directTouch) R.string.display_mode_direct_touch else R.string.display_mode_touchpad,
        )
        touchModeButton.contentDescription = desc
        touchModeButton.tooltipText = desc
    }

    private fun showNotice(text: String) {
        noticeToast?.cancel()
        noticeToast = Toast.makeText(this, text, Toast.LENGTH_SHORT).also { it.show() }
    }

    // ---- Floating toolbar ----

    private fun buildToolbar(): LinearLayout {
        val pill = GradientDrawable().apply {
            shape = GradientDrawable.RECTANGLE
            cornerRadius = dp(TOOLBAR_RADIUS_DP).toFloat()
            setColor(TOOLBAR_BG)
            setStroke(line(), TOOLBAR_STROKE)
        }

        val terminalButton = toolbarButton(">_", R.string.display_switch_terminal) {
            switchToTerminal()
        }
        touchModeButton = toolbarButton("↖", R.string.display_mode_touchpad) {
            toggleTouchMode()
        }
        keyboardButton = toolbarButton("Aa", R.string.display_toggle_keyboard) {
            toggleSoftKeyboard()
        }
        closeButton = toolbarButton("×", R.string.display_close_window) {
            closeActiveWindow()
        }
        toolbarActions = LinearLayout(this).apply {
            orientation = LinearLayout.HORIZONTAL
            gravity = Gravity.CENTER_VERTICAL
            addView(terminalButton, toolbarItemParams())
            addView(touchModeButton, toolbarItemParams())
            addView(keyboardButton, toolbarItemParams())
            addView(closeButton, toolbarItemParams())
        }
        toggleButton = toolbarButton("▸", R.string.display_toolbar_toggle) {
            toolbarExpanded = !toolbarExpanded
            toolbarActions.visibility = if (toolbarExpanded) View.VISIBLE else View.GONE
            toggleButton.text = if (toolbarExpanded) "▸" else "◂"
            wakeToolbar()
        }

        return LinearLayout(this).apply {
            orientation = LinearLayout.HORIZONTAL
            gravity = Gravity.CENTER_VERTICAL
            background = pill
            elevation = dp(4).toFloat()
            val pad = dp(4)
            setPadding(pad, 0, pad, 0)
            addView(toolbarActions)
            addView(toggleButton, toolbarItemParams())
        }
    }

    private fun toolbarButton(label: String, descriptionRes: Int, onClick: () -> Unit): TextView =
        TextView(this).apply {
            text = label
            setTextSize(TypedValue.COMPLEX_UNIT_DIP, TOOLBAR_LABEL_DP)
            setTextColor(Color.WHITE)
            gravity = Gravity.CENTER
            background = touchFeedback()
            contentDescription = getString(descriptionRes)
            tooltipText = contentDescription
            setOnClickListener {
                if (Privacy.locked(this@DisplayActivity)) return@setOnClickListener
                performHapticFeedback(HapticFeedbackConstants.KEYBOARD_TAP)
                wakeToolbar()
                onClick()
            }
        }

    private fun toolbarItemParams() =
        LinearLayout.LayoutParams(dp(TOOLBAR_ITEM_DP), dp(TOOLBAR_ITEM_DP))

    private fun updateToolbarState() {
        val hasActive = (service?.displayActiveWindowId ?: 0L) != 0L
        closeButton.isEnabled = hasActive
        closeButton.alpha = if (hasActive) 1f else 0.38f
    }

    private fun wakeToolbar() {
        toolbar.animate().cancel()
        toolbar.alpha = 1f
        scheduleToolbarFade()
    }

    private fun scheduleToolbarFade() {
        main.removeCallbacks(fadeToolbar)
        main.postDelayed(fadeToolbar, TOOLBAR_IDLE_MS)
    }

    private fun switchToTerminal() {
        startActivity(
            Intent(this, MainActivity::class.java).addFlags(Intent.FLAG_ACTIVITY_REORDER_TO_FRONT),
        )
    }

    private fun closeActiveWindow() {
        val s = service ?: return
        val m = s.machine
        val activeId = s.displayActiveWindowId
        if (m != 0L && activeId != 0L) {
            Native.displayCloseWindow(m, activeId)
        }
    }

    companion object {
        private const val AUTO_SCALE_OVERRIDE = 0f
        private const val AUTO_IME_WINDOW_MS = 1_500L
        private const val TOOLBAR_MARGIN_DP = 8
        private const val TOOLBAR_RADIUS_DP = 18
        private const val TOOLBAR_ITEM_DP = 36
        private const val TOOLBAR_LABEL_DP = 14f
        private const val TOOLBAR_BG = 0xCC1E1E24.toInt()
        private const val TOOLBAR_STROKE = 0x33FFFFFF
        private const val TOOLBAR_IDLE_ALPHA = 0.4f
        private const val TOOLBAR_IDLE_MS = 3_000L
        private const val TOOLBAR_FADE_MS = 250L
    }
}
