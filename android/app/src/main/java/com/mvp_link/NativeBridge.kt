package com.mvp_link

import org.json.JSONArray
import org.json.JSONObject

/**
 * A szerver pillanatképe – pontosan az a séma, amelyet a Rust `mvp_link_get_status`
 * ad vissza: `{ running, otp_code, otp_expires_in_secs, connected_client,
 * ip_addresses, port }`.
 */
data class ServerStatus(
    val running: Boolean,
    val otpCode: String?,
    val otpExpiresInSecs: Long,
    val connectedClient: String?,
    val ipAddresses: List<String>,
    val port: Int,
) {
    /** Az első elérhető cím `IP:port` formában (ezt kell a kliensnek megadni). */
    val address: String?
        get() = ipAddresses.firstOrNull()?.let { "$it:$port" }

    /** Az összes elérhető cím `IP:port` formában. */
    val allAddresses: List<String>
        get() = ipAddresses.map { "$it:$port" }

    companion object {
        val STOPPED = ServerStatus(false, null, 0L, null, emptyList(), 0)

        fun fromJson(json: JSONObject): ServerStatus {
            val addresses = mutableListOf<String>()
            val array = json.optJSONArray("ip_addresses") ?: JSONArray()
            for (index in 0 until array.length()) {
                val ip = array.optString(index, "")
                if (ip.isNotEmpty()) addresses.add(ip)
            }
            return ServerStatus(
                running = json.optBoolean("running", false),
                otpCode = json.optStringOrNull("otp_code"),
                otpExpiresInSecs = json.optLong("otp_expires_in_secs", 0L),
                connectedClient = json.optStringOrNull("connected_client"),
                ipAddresses = addresses,
                port = json.optInt("port", 0),
            )
        }

        private fun JSONObject.optStringOrNull(key: String): String? =
            if (isNull(key)) null else optString(key, "").takeIf { it.isNotEmpty() }
    }
}

/** Egy művelet (`start` / `stop` / `regenerateCode` / `disconnectClient`) eredménye. */
data class ActionResult(
    val ok: Boolean,
    val error: String?,
    val status: ServerStatus,
)

/**
 * A Rust mag (`libmvp_link_mobile_ffi.so`) vékony Kotlin burkolója.
 *
 * Minden natív hívás egy JSON karakterláncot ad vissza; a natív oldal
 * `catch_unwind`-del védett, így a Rust-pánik nem tud átjutni a JVM-be.
 * A JNI-szintű hiba `RuntimeException`-t dob, amelyet itt elkapunk.
 */
object NativeBridge {
    const val LIBRARY_NAME = "mvp_link_mobile_ffi"
    const val DEFAULT_PORT = 47123

    init {
        System.loadLibrary(LIBRARY_NAME)
    }

    // A natív metódusok nevében nincs aláhúzás, ezért a JNI-szimbólumok
    // „tiszta” nevek: Java_com_mvp_link_NativeBridge_nativeStart stb.
    @JvmStatic
    private external fun nativeStart(sharedDir: String, deviceName: String, port: Int): String

    @JvmStatic
    private external fun nativeStop(): String

    @JvmStatic
    private external fun nativeGetStatus(): String

    @JvmStatic
    private external fun nativeRegenerateCode(): String

    @JvmStatic
    private external fun nativeDisconnectClient(): String

    /**
     * Elindítja (vagy újraindítja) a szervert a megadott megosztott mappával.
     * `port = 0` esetén szabad portot választ az operációs rendszer; a tényleges
     * port a visszakapott `status.port` mezőben olvasható.
     */
    @JvmStatic
    fun start(sharedDir: String, deviceName: String, port: Int = DEFAULT_PORT): ActionResult =
        parseAction(runCatching { nativeStart(sharedDir, deviceName, port) })

    /** Kikapcsolja az elérhetőséget (a szerver leáll, a kód és a token törlődik). */
    @JvmStatic
    fun stop(): ActionResult = parseAction(runCatching { nativeStop() })

    /** A szerver aktuális állapota; hiba esetén [ServerStatus.STOPPED]. */
    @JvmStatic
    fun getStatus(): ServerStatus =
        runCatching { ServerStatus.fromJson(JSONObject(nativeGetStatus())) }
            .getOrElse { ServerStatus.STOPPED }

    /** Új, egyszer használatos 6 jegyű kódot kér (a zárolást is feloldja). */
    @JvmStatic
    fun regenerateCode(): ActionResult = parseAction(runCatching { nativeRegenerateCode() })

    /** Bontja az aktív kliens munkamenetét. */
    @JvmStatic
    fun disconnectClient(): ActionResult = parseAction(runCatching { nativeDisconnectClient() })

    private fun parseAction(raw: Result<String>): ActionResult {
        val text = raw.getOrElse { error ->
            return ActionResult(
                ok = false,
                error = "A natív réteg nem válaszolt: ${error.message ?: error.javaClass.simpleName}",
                status = ServerStatus.STOPPED,
            )
        }
        return try {
            val json = JSONObject(text)
            ActionResult(
                ok = json.optBoolean("ok", false),
                error = if (json.isNull("error")) null else json.optString("error", "").takeIf { it.isNotEmpty() },
                status = json.optJSONObject("status")?.let { ServerStatus.fromJson(it) } ?: ServerStatus.STOPPED,
            )
        } catch (e: Exception) {
            ActionResult(
                ok = false,
                error = "Érvénytelen válasz a natív rétegtől: ${e.message ?: e.javaClass.simpleName}",
                status = ServerStatus.STOPPED,
            )
        }
    }
}
