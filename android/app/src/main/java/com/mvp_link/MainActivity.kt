package com.mvp_link

import android.Manifest
import android.app.Activity
import android.content.Intent
import android.content.pm.PackageManager
import android.content.res.ColorStateList
import android.graphics.Color
import android.graphics.Typeface
import android.graphics.drawable.GradientDrawable
import android.os.Build
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.text.InputFilter
import android.text.InputType
import android.view.Gravity
import android.view.View
import android.view.ViewGroup.LayoutParams.MATCH_PARENT
import android.view.ViewGroup.LayoutParams.WRAP_CONTENT
import android.widget.Button
import android.widget.EditText
import android.widget.FrameLayout
import android.widget.LinearLayout
import android.widget.ScrollView
import android.widget.TextView

/**
 * Az MVP Link telefon oldali főképernyője.
 *
 * A felület 500 ms-onként a natív rétegtől kérdezi le a szerver állapotát
 * ([NativeBridge.getStatus]); a tényleges indítás/leállítás az előtérben futó
 * [LinkService]-ben történik. Az elérhetőség alapértelmezésben KI van
 * kapcsolva: amíg a felhasználó be nem kapcsolja, nem figyel semmilyen port és
 * nem hirdeti magát mDNS-en sem.
 */
class MainActivity : Activity() {

    private val handler = Handler(Looper.getMainLooper())
    private var resumed = false

    private lateinit var statusView: TextView
    private lateinit var otpView: TextView
    private lateinit var countdownView: TextView
    private lateinit var addressView: TextView
    private lateinit var clientView: TextView
    private lateinit var errorView: TextView
    private lateinit var toggleButton: Button
    private lateinit var regenerateButton: Button
    private lateinit var disconnectButton: Button
    private lateinit var nameInput: EditText
    private lateinit var portInput: EditText
    private lateinit var sharedDirView: TextView
    private lateinit var pickFolderButton: Button

    /** A jelenleg kiválasztott megosztott mappa (a mappaválasztó frissíti). */
    private var sharedDir: String = ""

    private val poller = object : Runnable {
        override fun run() {
            if (!resumed) return
            render(NativeBridge.getStatus())
            handler.postDelayed(this, POLL_MS)
        }
    }

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        sharedDir = LinkService.sharedDir(this)
        setContentView(buildContent())
        requestNotificationPermissionIfNeeded()
    }

    @Deprecated("Deprecated in Java")
    override fun onActivityResult(requestCode: Int, resultCode: Int, data: Intent?) {
        super.onActivityResult(requestCode, resultCode, data)
        if (requestCode == REQUEST_PICK_FOLDER) {
            val path = if (resultCode == RESULT_OK) {
                data?.getStringExtra(FolderPickerActivity.EXTRA_RESULT_PATH)
            } else {
                null
            }
            if (!path.isNullOrBlank()) {
                sharedDir = path
                LinkService.setSharedDir(this, path)
            } else {
                // Visszavonásnál is frissítjük: a választóban törölt mappa
                // helyett ilyenkor az alapértelmezett mappára esünk vissza.
                sharedDir = LinkService.sharedDir(this)
            }
            sharedDirView.text = sharedDir
        }
    }

    override fun onResume() {
        super.onResume()
        resumed = true
        handler.removeCallbacks(poller)
        handler.post(poller)
    }

    override fun onPause() {
        resumed = false
        handler.removeCallbacks(poller)
        super.onPause()
    }

    override fun onDestroy() {
        handler.removeCallbacks(poller)
        super.onDestroy()
    }

    // --- Felület felépítése --------------------------------------------------

    private fun buildContent(): View {
        val root = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            setPadding(dp(20), dp(24), dp(20), dp(24))
            setBackgroundColor(COLOR_BG)
        }

        root.addView(label("MVP Link", 30f, COLOR_ACCENT, bold = true))
        root.addView(label("LAN fájlküldő – telefon oldal", 14f, COLOR_MUTED))
        root.addView(vSpace(16))

        // Állapotkártya.
        val statusCard = card()
        statusView = label("", 15f, COLOR_MUTED, bold = true)
        otpView = TextView(this).apply {
            textSize = 46f
            typeface = Typeface.MONOSPACE
            gravity = Gravity.CENTER_HORIZONTAL
            letterSpacing = 0.12f
            setTextColor(COLOR_TEXT)
            setPadding(0, dp(10), 0, dp(2))
        }
        countdownView = TextView(this).apply {
            textSize = 13f
            gravity = Gravity.CENTER_HORIZONTAL
            setTextColor(COLOR_MUTED)
            setPadding(0, 0, 0, dp(12))
        }
        addressView = label("", 14f, COLOR_TEXT).apply { setPadding(0, 0, 0, dp(4)) }
        clientView = label("", 14f, COLOR_TEXT)
        statusCard.addView(statusView)
        statusCard.addView(otpView)
        statusCard.addView(countdownView)
        statusCard.addView(addressView)
        statusCard.addView(clientView)
        root.addView(statusCard, matchWidth())
        root.addView(vSpace(12))

        // Hibasáv (sikertelen indítás vagy érvénytelen port).
        errorView = TextView(this).apply {
            textSize = 13.5f
            setTextColor(COLOR_TEXT)
            setPadding(dp(12), dp(10), dp(12), dp(10))
            background = rounded(COLOR_ERROR_BG, COLOR_DANGER, 10f)
            visibility = View.GONE
        }
        root.addView(errorView, matchWidth())
        root.addView(vSpace(12))

        // Műveletgombok.
        toggleButton = button("Elérhetőség bekapcsolása", COLOR_ACCENT_DARK, COLOR_WHITE) { onToggle() }
        root.addView(toggleButton, matchWidth())
        root.addView(vSpace(8))

        val row = LinearLayout(this).apply { orientation = LinearLayout.HORIZONTAL }
        regenerateButton = button("Új kód", COLOR_CARD_HOVER, COLOR_TEXT) {
            LinkService.regenerateCode(this)
        }
        disconnectButton = button("Kliens bontása", COLOR_DANGER_DARK, COLOR_WHITE) {
            LinkService.disconnectClient(this)
        }
        row.addView(regenerateButton, weighted())
        row.addView(hSpace(8))
        row.addView(disconnectButton, weighted())
        root.addView(row, matchWidth())
        root.addView(vSpace(20))

        // Beállítások.
        val settingsCard = card()
        settingsCard.addView(label("Beállítások", 15f, COLOR_TEXT, bold = true))
        settingsCard.addView(vSpace(8))
        settingsCard.addView(label("Eszköz neve (ez jelenik meg a kliensen)", 12.5f, COLOR_MUTED))
        nameInput = EditText(this).apply {
            setText(LinkService.defaultDeviceName())
            setSingleLine(true)
            textSize = 15f
            setTextColor(COLOR_TEXT)
            setHintTextColor(COLOR_MUTED)
            filters = arrayOf(InputFilter.LengthFilter(64))
            backgroundTintList = ColorStateList.valueOf(COLOR_ACCENT)
        }
        settingsCard.addView(nameInput, matchWidth())
        settingsCard.addView(vSpace(8))
        settingsCard.addView(label("Port (47123 az alapértelmezett; 0 = szabad port)", 12.5f, COLOR_MUTED))
        portInput = EditText(this).apply {
            setText(NativeBridge.DEFAULT_PORT.toString())
            inputType = InputType.TYPE_CLASS_NUMBER
            setSingleLine(true)
            textSize = 15f
            setTextColor(COLOR_TEXT)
            setHintTextColor(COLOR_MUTED)
            filters = arrayOf(InputFilter.LengthFilter(5))
            backgroundTintList = ColorStateList.valueOf(COLOR_ACCENT)
        }
        settingsCard.addView(portInput, matchWidth())
        settingsCard.addView(vSpace(8))
        settingsCard.addView(label("Megosztott mappa", 12.5f, COLOR_MUTED))
        sharedDirView = label(sharedDir, 13f, COLOR_TEXT).apply {
            typeface = Typeface.MONOSPACE
            setTextIsSelectable(true)
            setPadding(0, dp(2), 0, dp(4))
        }
        settingsCard.addView(sharedDirView, matchWidth())
        pickFolderButton = button("Mappa kiválasztása…", COLOR_CARD_HOVER, COLOR_TEXT) { pickFolder() }
        settingsCard.addView(pickFolderButton, matchWidth())
        settingsCard.addView(vSpace(6))
        settingsCard.addView(
            label(
                "Ez a mappa érhető el a párosított kliens számára, a szerver semmit nem ér el rajta kívül. " +
                    "A kiválasztás a „Mappa kiválasztása…” gombbal történik; a beállítások kikapcsolt " +
                    "elérhetőség mellett szerkeszthetők.",
                12f,
                COLOR_MUTED,
            ),
        )
        root.addView(settingsCard, matchWidth())
        root.addView(vSpace(16))

        root.addView(
            label(
                "Csak helyi hálózat: nincs felhő, nincs fiók, nincs internetezés. A forgalom TLS-sel titkosított, " +
                    "a 6 jegyű kód 90 másodpercig érvényes és csak egyszer használható. Ha kikapcsolod az " +
                    "elérhetőséget vagy bontod a kapcsolatot, a munkamenet azonnal érvénytelenné válik.",
                12f,
                COLOR_MUTED,
            ),
            matchWidth(),
        )

        return ScrollView(this).apply {
            setBackgroundColor(COLOR_BG)
            isFillViewport = true
            // A ScrollView a FrameLayout leszármazottja, ezért annak LayoutParams-át használja.
            addView(root, FrameLayout.LayoutParams(MATCH_PARENT, WRAP_CONTENT))
        }
    }

    // --- Műveletek -----------------------------------------------------------

    private fun onToggle() {
        val status = NativeBridge.getStatus()
        if (status.running) {
            LinkService.lastStartError = null
            LinkService.stop(this)
            return
        }

        val portText = portInput.text.toString().trim()
        val port = if (portText.isEmpty()) NativeBridge.DEFAULT_PORT else portText.toIntOrNull()
        if (port == null || port !in 0..65535) {
            LinkService.lastStartError = "A port 0 és 65535 közötti egész szám legyen."
            render(status)
            return
        }
        val name = nameInput.text.toString().trim().ifEmpty { LinkService.defaultDeviceName() }
        LinkService.lastStartError = null
        LinkService.start(this, sharedDir, name, port)
        // A natív indítás az előtér-szolgáltatásban fut le; a poller hamarosan frissít.
    }

    /** Megnyitja a mappaválasztót a jelenlegi megosztott mappáról indulva. */
    private fun pickFolder() {
        if (NativeBridge.getStatus().running) return
        val intent = Intent(this, FolderPickerActivity::class.java)
            .putExtra(FolderPickerActivity.EXTRA_START_DIR, sharedDir)
        @Suppress("DEPRECATION")
        startActivityForResult(intent, REQUEST_PICK_FOLDER)
    }

    // --- Állapot megjelenítése -----------------------------------------------

    private fun render(status: ServerStatus) {
        val running = status.running
        statusView.text = if (running) "Elérhetőség: BEKAPCSOLVA" else "Elérhetőség: KIKAPCSOLVA"
        statusView.setTextColor(if (running) COLOR_SUCCESS else COLOR_MUTED)

        val code = status.otpCode
        when {
            !running -> {
                otpView.text = "––– –––"
                otpView.setTextColor(COLOR_MUTED)
                countdownView.text = ""
            }
            code == null -> {
                // A szerver csak azt árulja el, hogy nincs érvényes kód: az
                // lehet lejárt, felhasznált vagy zárolt. A szöveg ezért mindhármat fedi.
                otpView.text = "LEJÁRT"
                otpView.setTextColor(COLOR_WARN)
                countdownView.text =
                    "A kód lejárt, már felhasználták, vagy zárolva van. Nyomd meg az „Új kód” gombot."
            }
            else -> {
                otpView.text = if (code.length == 6) "${code.substring(0, 3)} ${code.substring(3)}" else code
                otpView.setTextColor(COLOR_TEXT)
                countdownView.text =
                    "A kód ${status.otpExpiresInSecs} másodpercig érvényes, és csak egyszer használható."
            }
        }

        addressView.text = when {
            !running -> "Cím a kliensen: –"
            status.allAddresses.isNotEmpty() ->
                "Cím a kliensen:\n" + status.allAddresses.joinToString("\n")
            else -> "Nem található hálózati cím – csatlakozz Wi-Fi hálózathoz."
        }
        clientView.text = when {
            !running -> ""
            status.connectedClient != null -> "Csatlakozott kliens: ${status.connectedClient}"
            else -> "Nincs csatlakozott kliens."
        }

        toggleButton.text = if (running) "Elérhetőség kikapcsolása" else "Elérhetőség bekapcsolása"
        toggleButton.backgroundTintList =
            ColorStateList.valueOf(if (running) COLOR_DANGER_DARK else COLOR_ACCENT_DARK)

        val canRegenerate = running
        val canDisconnect = running && status.connectedClient != null
        regenerateButton.isEnabled = canRegenerate
        regenerateButton.alpha = if (canRegenerate) 1f else 0.4f
        disconnectButton.isEnabled = canDisconnect
        disconnectButton.alpha = if (canDisconnect) 1f else 0.4f

        // Futó szerver mellett a beállítások nem módosíthatók: a változás
        // újraindítást igényelne, ami a munkamenetet is bontaná.
        nameInput.isEnabled = !running
        nameInput.alpha = if (running) 0.55f else 1f
        portInput.isEnabled = !running
        portInput.alpha = if (running) 0.55f else 1f
        pickFolderButton.isEnabled = !running
        pickFolderButton.alpha = if (running) 0.55f else 1f

        val error = if (running) null else LinkService.lastStartError
        if (error != null) {
            errorView.text = error
            errorView.visibility = View.VISIBLE
        } else {
            errorView.visibility = View.GONE
        }
    }

    // --- Segédek -------------------------------------------------------------

    private fun requestNotificationPermissionIfNeeded() {
        if (Build.VERSION.SDK_INT >= 33 &&
            checkSelfPermission(Manifest.permission.POST_NOTIFICATIONS) != PackageManager.PERMISSION_GRANTED
        ) {
            requestPermissions(arrayOf(Manifest.permission.POST_NOTIFICATIONS), REQUEST_NOTIFICATIONS)
        }
    }

    private fun dp(value: Int): Int = (value * resources.displayMetrics.density).toInt()

    private fun label(text: String, sizeSp: Float, color: Int, bold: Boolean = false): TextView =
        TextView(this).apply {
            this.text = text
            textSize = sizeSp
            setTextColor(color)
            if (bold) setTypeface(Typeface.DEFAULT_BOLD)
        }

    private fun button(
        text: String,
        background: Int,
        foreground: Int,
        onClick: () -> Unit,
    ): Button = Button(this).apply {
        this.text = text
        textSize = 14.5f
        isAllCaps = false
        setTextColor(foreground)
        backgroundTintList = ColorStateList.valueOf(background)
        minHeight = dp(48)
        setOnClickListener { onClick() }
    }

    private fun card(): LinearLayout = LinearLayout(this).apply {
        orientation = LinearLayout.VERTICAL
        setPadding(dp(16), dp(16), dp(16), dp(16))
        background = rounded(COLOR_CARD, COLOR_BORDER, 12f)
    }

    private fun rounded(fill: Int, stroke: Int, radiusDp: Float): GradientDrawable =
        GradientDrawable().apply {
            shape = GradientDrawable.RECTANGLE
            cornerRadius = radiusDp * resources.displayMetrics.density
            setColor(fill)
            setStroke(dp(1), stroke)
        }

    private fun matchWidth(): LinearLayout.LayoutParams =
        LinearLayout.LayoutParams(MATCH_PARENT, WRAP_CONTENT)

    private fun weighted(): LinearLayout.LayoutParams =
        LinearLayout.LayoutParams(0, WRAP_CONTENT, 1f)

    private fun vSpace(heightDp: Int): View = View(this).apply {
        layoutParams = LinearLayout.LayoutParams(1, dp(heightDp))
    }

    private fun hSpace(widthDp: Int): View = View(this).apply {
        layoutParams = LinearLayout.LayoutParams(dp(widthDp), 1)
    }

    companion object {
        private const val POLL_MS = 500L
        private const val REQUEST_NOTIFICATIONS = 1
        private const val REQUEST_PICK_FOLDER = 2

        private val COLOR_BG = Color.parseColor("#0F1117")
        private val COLOR_CARD = Color.parseColor("#1F2330")
        private val COLOR_CARD_HOVER = Color.parseColor("#282D3C")
        private val COLOR_BORDER = Color.parseColor("#343A4C")
        private val COLOR_ACCENT = Color.parseColor("#60A5FF")
        private val COLOR_ACCENT_DARK = Color.parseColor("#2D60B8")
        private val COLOR_SUCCESS = Color.parseColor("#56CD90")
        private val COLOR_WARN = Color.parseColor("#FFC460")
        private val COLOR_DANGER = Color.parseColor("#FF7070")
        private val COLOR_DANGER_DARK = Color.parseColor("#8C3030")
        private val COLOR_ERROR_BG = Color.parseColor("#3A1A1E")
        private val COLOR_TEXT = Color.parseColor("#E8ECF4")
        private val COLOR_MUTED = Color.parseColor("#949DB0")
        private val COLOR_WHITE = Color.parseColor("#FFFFFF")
    }
}
