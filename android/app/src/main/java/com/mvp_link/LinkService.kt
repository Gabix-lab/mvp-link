package com.mvp_link

import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.content.Context
import android.content.Intent
import android.net.wifi.WifiManager
import android.os.Build
import android.os.Handler
import android.os.IBinder
import android.os.Looper
import java.io.File

/**
 * Előtér-szolgáltatás, amely életben tartja a beágyazott MVP Link szervert,
 * amíg az elérhetőség be van kapcsolva.
 *
 * Az értesítésben a párosító kód, a hátralévő idő és az elérhető cím látszik,
 * így a felhasználó az app elhagyása után is be tudja írni a kódot a kliensen.
 * A szolgáltatás leállásakor (vagy ha a rendszer leállítja) a szerver is
 * leáll, és a munkamenet-token megsemmisül.
 */
class LinkService : Service() {

    private val handler = Handler(Looper.getMainLooper())
    private var multicastLock: WifiManager.MulticastLock? = null
    @Volatile
    private var lastStatus: ServerStatus = ServerStatus.STOPPED

    private val ticker = object : Runnable {
        override fun run() {
            val status = NativeBridge.getStatus()
            lastStatus = status
            if (!status.running) {
                // A szerver valamiért leállt: takarítsunk el mindent.
                shutdownService()
                return
            }
            notifyStatus(status)
            handler.postDelayed(this, TICK_MS)
        }
    }

    override fun onBind(intent: Intent?): IBinder? = null

    override fun onCreate() {
        super.onCreate()
        val manager = getSystemService(NotificationManager::class.java)
        val channel = NotificationChannel(
            CHANNEL_ID,
            getString(R.string.notification_channel_name),
            NotificationManager.IMPORTANCE_LOW,
        ).apply {
            description = getString(R.string.notification_channel_description)
            setShowBadge(false)
        }
        manager.createNotificationChannel(channel)
    }

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        when (intent?.action) {
            ACTION_START -> handleStart(intent)
            ACTION_STOP -> {
                NativeBridge.stop()
                shutdownService()
            }
            ACTION_REGENERATE -> {
                NativeBridge.regenerateCode()
                refreshNow()
            }
            ACTION_DISCONNECT -> {
                NativeBridge.disconnectClient()
                refreshNow()
            }
            else -> {
                // Rendszer általi újraindítás (pl. folyamat újraindult): nem
                // indítunk magunktól szervert, csak leállunk.
                if (!lastStatus.running) shutdownService()
            }
        }
        return START_NOT_STICKY
    }

    private fun handleStart(intent: Intent) {
        val sharedDir = intent.getStringExtra(EXTRA_SHARED_DIR) ?: sharedDir(this)
        val deviceName = intent.getStringExtra(EXTRA_DEVICE_NAME) ?: defaultDeviceName()
        val port = intent.getIntExtra(EXTRA_PORT, NativeBridge.DEFAULT_PORT)

        // Előbb előtérbe lépünk, mielőtt a natív indítás (TLS, mDNS) elindulna.
        startForeground(NOTIFICATION_ID, buildNotification(ServerStatus.STOPPED, "Indítás…"))

        val result = NativeBridge.start(sharedDir, deviceName, port)
        if (!result.ok) {
            lastStartError = result.error
            lastStatus = ServerStatus.STOPPED
            shutdownService()
            return
        }
        lastStartError = null
        lastStatus = result.status
        acquireMulticastLock()
        notifyStatus(result.status)
        handler.removeCallbacks(ticker)
        handler.postDelayed(ticker, TICK_MS)
    }

    private fun refreshNow() {
        val status = NativeBridge.getStatus()
        if (status.running) {
            lastStatus = status
            notifyStatus(status)
        } else {
            shutdownService()
        }
    }

    private fun shutdownService() {
        handler.removeCallbacks(ticker)
        releaseMulticastLock()
        lastStatus = ServerStatus.STOPPED
        stopForeground(STOP_FOREGROUND_REMOVE)
        stopSelf()
    }

    override fun onDestroy() {
        handler.removeCallbacks(ticker)
        releaseMulticastLock()
        // Ha a rendszer bontja meg a szolgáltatást, a szerver se maradjon futva.
        NativeBridge.stop()
        lastStatus = ServerStatus.STOPPED
        super.onDestroy()
    }

    // --- Értesítés -----------------------------------------------------------

    private fun notifyStatus(status: ServerStatus) {
        getSystemService(NotificationManager::class.java)
            .notify(NOTIFICATION_ID, buildNotification(status, null))
    }

    private fun buildNotification(status: ServerStatus, overrideText: String?): Notification {
        val openApp = PendingIntent.getActivity(
            this,
            0,
            Intent(this, MainActivity::class.java),
            PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE,
        )
        val text = overrideText ?: if (status.running) {
            val code = status.otpCode
                ?.let { "Kód: $it (${status.otpExpiresInSecs} mp)" }
                ?: "Nincs érvényes kód – nyisd meg az appot"
            val address = status.address?.let { " · $it" } ?: ""
            "$code$address"
        } else {
            "Az elérhetőség ki van kapcsolva."
        }
        return Notification.Builder(this, CHANNEL_ID)
            .setSmallIcon(android.R.drawable.stat_sys_upload)
            .setContentTitle(getString(R.string.app_name))
            .setContentText(text)
            .setContentIntent(openApp)
            .setOngoing(true)
            .setOnlyAlertOnce(true)
            .setCategory(Notification.CATEGORY_SERVICE)
            .build()
    }

    // --- Wi-Fi multicast zár (mDNS) -------------------------------------------

    private fun acquireMulticastLock() {
        if (multicastLock?.isHeld == true) return
        val wifi = applicationContext.getSystemService(Context.WIFI_SERVICE) as? WifiManager ?: return
        val lock = wifi.createMulticastLock(MULTICAST_LOCK_TAG).apply {
            setReferenceCounted(false)
        }
        lock.acquire()
        multicastLock = lock
    }

    private fun releaseMulticastLock() {
        val lock = multicastLock ?: return
        multicastLock = null
        if (lock.isHeld) {
            runCatching { lock.release() }
        }
    }

    companion object {
        private const val CHANNEL_ID = "mvp_link_status"
        private const val NOTIFICATION_ID = 4712
        private const val TICK_MS = 1000L
        private const val MULTICAST_LOCK_TAG = "mvp_link_mdns"
        private const val PREFS_NAME = "mvp_link_prefs"
        private const val PREF_SHARED_DIR = "shared_dir"

        const val ACTION_START = "com.mvp_link.action.START"
        const val ACTION_STOP = "com.mvp_link.action.STOP"
        const val ACTION_REGENERATE = "com.mvp_link.action.REGENERATE"
        const val ACTION_DISCONNECT = "com.mvp_link.action.DISCONNECT"
        const val EXTRA_SHARED_DIR = "shared_dir"
        const val EXTRA_DEVICE_NAME = "device_name"
        const val EXTRA_PORT = "port"

        /** Az utolsó sikertelen indítás hibaüzenete (a felület ezt jeleníti meg). */
        @Volatile
        @JvmStatic
        var lastStartError: String? = null

        /**
         * A megosztott mappa alapértelmezett helye:
         * `Android/data/com.mvp_link/files/MVP-Link` (nem kér tárolási engedélyt).
         */
        @JvmStatic
        fun defaultSharedDir(context: Context): String {
            val base = context.getExternalFilesDir(null) ?: context.filesDir
            val dir = File(base, "MVP-Link")
            if (!dir.exists()) {
                dir.mkdirs()
            }
            return dir.absolutePath
        }

        /**
         * A ténylegesen megosztott mappa: a felhasználó által a mappaválasztóval
         * kiválasztott útvonal (elmentve), ha az még létező mappa; különben az
         * alapértelmezett `MVP-Link` mappa.
         */
        @JvmStatic
        fun sharedDir(context: Context): String {
            val saved = context.getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE)
                .getString(PREF_SHARED_DIR, null)
            if (!saved.isNullOrBlank()) {
                val dir = File(saved)
                if (dir.isDirectory) return dir.absolutePath
            }
            return defaultSharedDir(context)
        }

        /** Elmenti a mappaválasztóval kiválasztott megosztott mappát. */
        @JvmStatic
        fun setSharedDir(context: Context, path: String) {
            context.getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE)
                .edit()
                .putString(PREF_SHARED_DIR, path)
                .apply()
        }

        /** Alapértelmezett eszköznév: „<készülék neve> – MVP Link”. */
        @JvmStatic
        fun defaultDeviceName(): String {
            val model = (Build.MODEL ?: "").trim().ifEmpty { "Android" }
            return "$model – MVP Link".take(64)
        }

        /** Elindítja az elérhetőséget előtér-szolgáltatásként. */
        @JvmStatic
        fun start(context: Context, sharedDir: String, deviceName: String, port: Int) {
            val intent = Intent(context, LinkService::class.java)
                .setAction(ACTION_START)
                .putExtra(EXTRA_SHARED_DIR, sharedDir)
                .putExtra(EXTRA_DEVICE_NAME, deviceName)
                .putExtra(EXTRA_PORT, port)
            context.startForegroundService(intent)
        }

        @JvmStatic
        fun stop(context: Context) = sendAction(context, ACTION_STOP)

        @JvmStatic
        fun regenerateCode(context: Context) = sendAction(context, ACTION_REGENERATE)

        @JvmStatic
        fun disconnectClient(context: Context) = sendAction(context, ACTION_DISCONNECT)

        private fun sendAction(context: Context, action: String) {
            context.startService(Intent(context, LinkService::class.java).setAction(action))
        }
    }
}
