package com.mvp_link

import android.Manifest
import android.app.Activity
import android.app.AlertDialog
import android.content.Intent
import android.content.pm.PackageManager
import android.content.res.ColorStateList
import android.graphics.Color
import android.graphics.Typeface
import android.graphics.drawable.GradientDrawable
import android.net.Uri
import android.os.Build
import android.os.Bundle
import android.os.Environment
import android.provider.Settings
import android.text.InputFilter
import android.text.InputType
import android.text.TextUtils
import android.view.Gravity
import android.view.View
import android.view.ViewGroup.LayoutParams.MATCH_PARENT
import android.view.ViewGroup.LayoutParams.WRAP_CONTENT
import android.view.WindowManager
import android.widget.Button
import android.widget.EditText
import android.widget.FrameLayout
import android.widget.LinearLayout
import android.widget.ScrollView
import android.widget.TextView
import android.widget.Toast
import java.io.File

/**
 * Egyszerű mappaválasztó a megosztott mappa kiválasztásához.
 *
 * A beágyazott Rust szerver valódi fájlrendszer-útvonalat vár, ezért ez a
 * képernyő a valódi könyvtárakat böngészi (`File.listFiles()`), és a
 * kiválasztott mappa abszolút útvonalát adja vissza a [MainActivity]-nek.
 * (A SAF fa-választó `content://` URI-t adna, amit a Rust szerver nem tud
 * olvasni.)
 *
 * A választón belül az aktuális mappában új mappa hozható létre
 * („Új mappa”), és az alkönyvtárak soronkénti „Törlés” gombjával – megerősítő
 * kérdés után – mappa törölhető (a tartalmával együtt).
 *
 * Android 11+ (API 30) alatt a belső tárhely tetszőleges mappájához a
 * „Minden fájlhoz hozzáférés” (`MANAGE_EXTERNAL_STORAGE`) engedély kell; a
 * képernyő ezt felajánlja, de engedély nélkül is lehet választani a saját
 * mappákból és a médiamappákból. Android 10 alatt a
 * `READ_EXTERNAL_STORAGE` engedélyt kéri.
 */
class FolderPickerActivity : Activity() {

    private lateinit var current: File

    private lateinit var pathView: TextView
    private lateinit var permissionBanner: LinearLayout
    private lateinit var permissionText: TextView
    private lateinit var permissionButton: Button
    private lateinit var selectButton: Button
    private lateinit var listContainer: LinearLayout

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        val startDir = intent.getStringExtra(EXTRA_START_DIR)
            ?.let { File(it) }
            ?.takeIf { it.isDirectory }
            ?: File(Environment.getExternalStorageDirectory().absolutePath)
        current = startDir
        setContentView(buildContent())
    }

    override fun onResume() {
        super.onResume()
        // Visszatéréskor (pl. az engedély bekapcsolása után) újraolvassuk a mappát.
        refresh()
    }

    @Deprecated("Deprecated in Java")
    override fun onBackPressed() {
        if (!goUp()) {
            super.onBackPressed()
        }
    }

    override fun onRequestPermissionsResult(
        requestCode: Int,
        permissions: Array<out String>,
        grantResults: IntArray,
    ) {
        super.onRequestPermissionsResult(requestCode, permissions, grantResults)
        refresh()
    }

    // --- Felület felépítése --------------------------------------------------

    private fun buildContent(): View {
        val root = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            setPadding(dp(20), dp(24), dp(20), dp(16))
            setBackgroundColor(COLOR_BG)
        }

        root.addView(label("Megosztott mappa", 24f, COLOR_ACCENT, bold = true))
        root.addView(label("Válaszd ki, melyik mappát oszd meg a párosított klienssel.", 13.5f, COLOR_MUTED))
        root.addView(vSpace(12))

        // Engedély-figyelmeztetés (csak ha nincs elég hozzáférés).
        permissionBanner = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            setPadding(dp(12), dp(10), dp(12), dp(10))
            background = rounded(COLOR_WARN_BG, COLOR_WARN, 10f)
        }
        permissionText = label("", 13f, COLOR_TEXT)
        permissionButton = button("Engedélyezés", COLOR_CARD_HOVER, COLOR_TEXT) { onPermissionButton() }
        permissionBanner.addView(permissionText, matchWidth())
        permissionBanner.addView(vSpace(8))
        permissionBanner.addView(permissionButton, matchWidth())
        root.addView(permissionBanner, matchWidth())
        root.addView(vSpace(12))

        // Aktuális útvonal.
        pathView = label("", 14f, COLOR_TEXT).apply {
            typeface = Typeface.MONOSPACE
            setTextIsSelectable(true)
            setPadding(dp(12), dp(10), dp(12), dp(10))
            background = rounded(COLOR_CARD, COLOR_BORDER, 10f)
        }
        root.addView(pathView, matchWidth())
        root.addView(vSpace(8))

        // Gyorsnavigáció két sorban.
        val navRow1 = LinearLayout(this).apply { orientation = LinearLayout.HORIZONTAL }
        navRow1.addView(button("↑ Fel", COLOR_CARD_HOVER, COLOR_TEXT) { goUp() }, weighted())
        navRow1.addView(hSpace(8))
        navRow1.addView(
            button("Belső tárhely", COLOR_CARD_HOVER, COLOR_TEXT) {
                setCurrent(File(Environment.getExternalStorageDirectory().absolutePath))
            },
            weighted(),
        )
        root.addView(navRow1, matchWidth())
        root.addView(vSpace(8))

        val navRow2 = LinearLayout(this).apply { orientation = LinearLayout.HORIZONTAL }
        navRow2.addView(
            button("App mappája", COLOR_CARD_HOVER, COLOR_TEXT) {
                setCurrent(File(getExternalFilesDir(null)?.absolutePath ?: filesDir.absolutePath))
            },
            weighted(),
        )
        navRow2.addView(hSpace(8))
        navRow2.addView(
            button("Alapértelmezett", COLOR_CARD_HOVER, COLOR_TEXT) {
                setCurrent(File(LinkService.defaultSharedDir(this@FolderPickerActivity)))
            },
            weighted(),
        )
        root.addView(navRow2, matchWidth())
        root.addView(vSpace(8))

        // Új mappa létrehozása az aktuális mappában.
        root.addView(
            button("＋  Új mappa", COLOR_CARD_HOVER, COLOR_TEXT) { createFolder() },
            matchWidth(),
        )
        root.addView(vSpace(10))

        // Almappák listája (görgethető, a maradék helyet kitölti).
        listContainer = LinearLayout(this).apply { orientation = LinearLayout.VERTICAL }
        val scroll = ScrollView(this).apply {
            isFillViewport = true
            addView(listContainer, FrameLayout.LayoutParams(MATCH_PARENT, WRAP_CONTENT))
        }
        root.addView(scroll, LinearLayout.LayoutParams(MATCH_PARENT, 0, 1f))
        root.addView(vSpace(10))

        selectButton = button("Ez a mappa kiválasztása", COLOR_ACCENT_DARK, COLOR_WHITE) { selectCurrent() }
        root.addView(selectButton, matchWidth())

        return root
    }

    // --- Navigáció -----------------------------------------------------------

    private fun setCurrent(dir: File) {
        current = dir
        refresh()
    }

    /** Egy szinttel feljebb lép, ha a szülőmappa olvasható. */
    private fun goUp(): Boolean {
        val parent = current.parentFile ?: return false
        if (!parent.isDirectory || parent.listFiles() == null) return false
        current = parent
        refresh()
        return true
    }

    private fun selectCurrent() {
        setResult(RESULT_OK, Intent().putExtra(EXTRA_RESULT_PATH, current.absolutePath))
        finish()
    }

    // --- Megjelenítés --------------------------------------------------------

    private fun refresh() {
        pathView.text = current.absolutePath
        updatePermissionBanner()

        listContainer.removeAllViews()
        val entries = current.listFiles()
        if (entries == null) {
            listContainer.addView(
                notice("Ez a mappa nem olvasható. Android 11+ alatt engedélyezd a „Minden fájlhoz hozzáférést”."),
            )
            return
        }
        val dirs = entries
            .filter { it.isDirectory && !it.name.startsWith(".") }
            .sortedBy { it.name.lowercase() }
        if (dirs.isEmpty()) {
            listContainer.addView(notice("Ebben a mappában nincs alkönyvtár."))
            return
        }
        for (dir in dirs) {
            addFolderRow(dir)
        }
    }

    private fun addFolderRow(dir: File) {
        val row = LinearLayout(this).apply {
            orientation = LinearLayout.HORIZONTAL
            gravity = Gravity.CENTER_VERTICAL
            setPadding(dp(14), dp(13), dp(14), dp(13))
            background = rounded(COLOR_CARD, COLOR_BORDER, 10f)
            isClickable = true
            isFocusable = true
            setOnClickListener {
                current = dir
                refresh()
            }
        }
        val name = TextView(this).apply {
            text = dir.name
            textSize = 15f
            setTextColor(COLOR_TEXT)
            maxLines = 1
            ellipsize = TextUtils.TruncateAt.END
        }
        row.addView(name, LinearLayout.LayoutParams(0, WRAP_CONTENT, 1f))
        val delete = Button(this).apply {
            text = "Törlés"
            textSize = 12f
            isAllCaps = false
            setTextColor(COLOR_DANGER)
            backgroundTintList = ColorStateList.valueOf(COLOR_DANGER_BG)
            minHeight = dp(36)
            minWidth = 0
            minimumWidth = 0
            setPadding(dp(10), 0, dp(10), 0)
            setOnClickListener { confirmDelete(dir) }
        }
        row.addView(delete)
        val arrow = TextView(this).apply {
            text = "›"
            textSize = 20f
            setTextColor(COLOR_MUTED)
            setPadding(dp(8), 0, 0, 0)
        }
        row.addView(arrow)
        listContainer.addView(
            row,
            LinearLayout.LayoutParams(MATCH_PARENT, WRAP_CONTENT).apply { bottomMargin = dp(6) },
        )
    }

    // --- Mappák létrehozása és törlése ----------------------------------------

    /** Új mappa létrehozása az aktuális mappában, névbekérő párbeszéddel. */
    private fun createFolder() {
        val input = EditText(this).apply {
            hint = "Mappa neve"
            inputType = InputType.TYPE_CLASS_TEXT or InputType.TYPE_TEXT_FLAG_NO_SUGGESTIONS
            filters = arrayOf(InputFilter.LengthFilter(MAX_NAME_LENGTH))
            setSingleLine(true)
        }
        val dialog = AlertDialog.Builder(this)
            .setTitle("Új mappa")
            .setMessage("Létrehozás itt: ${current.absolutePath}")
            .setView(input)
            .setPositiveButton("Létrehozás", null)
            .setNegativeButton("Mégse", null)
            .create()
        dialog.setOnShowListener {
            dialog.getButton(AlertDialog.BUTTON_POSITIVE).setOnClickListener {
                val name = input.text.toString().trim()
                val error = validateFolderName(name)
                if (error != null) {
                    Toast.makeText(this, error, Toast.LENGTH_SHORT).show()
                    return@setOnClickListener
                }
                val target = File(current, name)
                val ok = try {
                    target.mkdir()
                } catch (e: SecurityException) {
                    false
                }
                if (ok) {
                    dialog.dismiss()
                    refresh()
                    Toast.makeText(this, "Mappa létrehozva: $name", Toast.LENGTH_SHORT).show()
                } else {
                    val reason = if (target.exists()) {
                        "Már létezik ilyen nevű mappa."
                    } else {
                        "Nem sikerült létrehozni a mappát (nincs írási engedély)."
                    }
                    Toast.makeText(this, reason, Toast.LENGTH_SHORT).show()
                }
            }
        }
        dialog.window?.setSoftInputMode(WindowManager.LayoutParams.SOFT_INPUT_STATE_VISIBLE)
        dialog.show()
        input.requestFocus()
    }

    /** Ellenőrzi az új mappa nevét; hibánál magyar üzenetet, különben null-t ad. */
    private fun validateFolderName(name: String): String? = when {
        name.isEmpty() -> "Adj meg egy nevet a mappának."
        name == "." || name == ".." -> "Ez a név nem használható."
        name.startsWith(".") -> "A mappanév nem kezdődhet ponttal."
        name.any { it == '/' || it == '\\' || it == '\u0000' } -> "A név nem tartalmazhat / vagy \\ jelet."
        name.length > MAX_NAME_LENGTH -> "A név legfeljebb $MAX_NAME_LENGTH karakter lehet."
        else -> null
    }

    /** Megerősítő kérdés, majd a mappa törlése a teljes tartalmával. */
    private fun confirmDelete(dir: File) {
        val count = countChildren(dir)
        val message = buildString {
            append("Biztosan törlöd a(z) „${dir.name}” mappát?")
            if (count > 0) {
                append("\n\nA mappában lévő összes fájl és alkönyvtár is törlődik.")
            }
            if (dir.absolutePath == LinkService.sharedDir(this@FolderPickerActivity)) {
                append("\n\nEz a most megosztott mappa – törlés után az alapértelmezett mappa lesz megosztva.")
            }
        }
        AlertDialog.Builder(this)
            .setTitle("Mappa törlése")
            .setMessage(message)
            .setPositiveButton("Törlés") { _, _ -> deleteFolder(dir) }
            .setNegativeButton("Mégse", null)
            .show()
    }

    private fun deleteFolder(dir: File) {
        val ok = try {
            dir.deleteRecursively()
        } catch (e: SecurityException) {
            false
        }
        if (ok || !dir.exists()) {
            refresh()
            Toast.makeText(this, "Mappa törölve: ${dir.name}", Toast.LENGTH_SHORT).show()
        } else {
            Toast.makeText(
                this,
                "Nem sikerült törölni a mappát (nincs írási engedély, vagy néhány fájl védett).",
                Toast.LENGTH_LONG,
            ).show()
            refresh()
        }
    }

    /** Összes fájl és mappa száma a fa alatt (megerősítő üzenethez; hibánál 0). */
    private fun countChildren(dir: File): Int =
        try {
            dir.walkTopDown().count { it != dir }
        } catch (e: SecurityException) {
            0
        }

    private fun notice(text: String): TextView =
        label(text, 14f, COLOR_MUTED).apply {
            setPadding(dp(4), dp(12), dp(4), dp(12))
        }

    // --- Engedélyek ----------------------------------------------------------

    private fun updatePermissionBanner() {
        if (Build.VERSION.SDK_INT >= 30) {
            if (Environment.isExternalStorageManager()) {
                permissionBanner.visibility = View.GONE
            } else {
                permissionText.text =
                    "Android 11+: a belső tároló minden mappájához külön engedély kell. " +
                        "Engedélyezd az MVP Link számára a „Minden fájlhoz hozzáférést”."
                permissionBanner.visibility = View.VISIBLE
            }
        } else if (checkSelfPermission(Manifest.permission.READ_EXTERNAL_STORAGE) !=
                PackageManager.PERMISSION_GRANTED ||
            checkSelfPermission(Manifest.permission.WRITE_EXTERNAL_STORAGE) !=
                PackageManager.PERMISSION_GRANTED
        ) {
            permissionText.text = "A belső tároló olvasásához és írásához engedély szükséges."
            permissionBanner.visibility = View.VISIBLE
        } else {
            permissionBanner.visibility = View.GONE
        }
    }

    private fun onPermissionButton() {
        if (Build.VERSION.SDK_INT >= 30) {
            if (Environment.isExternalStorageManager()) return
            val uri = Uri.parse("package:$packageName")
            try {
                startActivity(Intent(Settings.ACTION_MANAGE_APP_ALL_FILES_ACCESS_PERMISSION, uri))
            } catch (e: Exception) {
                // Egyes gyártói rendszereken csak az általános lista nyílik meg.
                runCatching { startActivity(Intent(Settings.ACTION_MANAGE_ALL_FILES_ACCESS_PERMISSION)) }
            }
        } else {
            requestPermissions(
                arrayOf(
                    Manifest.permission.READ_EXTERNAL_STORAGE,
                    Manifest.permission.WRITE_EXTERNAL_STORAGE,
                ),
                REQUEST_READ,
            )
        }
    }

    // --- Segédek -------------------------------------------------------------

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
        textSize = 13.5f
        isAllCaps = false
        setTextColor(foreground)
        backgroundTintList = ColorStateList.valueOf(background)
        minHeight = dp(44)
        setPadding(dp(8), 0, dp(8), 0)
        setOnClickListener { onClick() }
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
        /** Kezdő mappa (a megosztott mappa jelenlegi útvonala). */
        const val EXTRA_START_DIR = "start_dir"
        /** A kiválasztott mappa abszolút útvonala az eredményben. */
        const val EXTRA_RESULT_PATH = "result_path"
        private const val REQUEST_READ = 1
        private const val MAX_NAME_LENGTH = 100

        private val COLOR_BG = Color.parseColor("#0F1117")
        private val COLOR_CARD = Color.parseColor("#1F2330")
        private val COLOR_CARD_HOVER = Color.parseColor("#282D3C")
        private val COLOR_BORDER = Color.parseColor("#343A4C")
        private val COLOR_ACCENT = Color.parseColor("#60A5FF")
        private val COLOR_ACCENT_DARK = Color.parseColor("#2D60B8")
        private val COLOR_WARN = Color.parseColor("#FFC460")
        private val COLOR_WARN_BG = Color.parseColor("#3A2E1A")
        private val COLOR_TEXT = Color.parseColor("#E8ECF4")
        private val COLOR_MUTED = Color.parseColor("#949DB0")
        private val COLOR_WHITE = Color.parseColor("#FFFFFF")
        private val COLOR_DANGER = Color.parseColor("#FF7A7A")
        private val COLOR_DANGER_BG = Color.parseColor("#4A2026")
    }
}
