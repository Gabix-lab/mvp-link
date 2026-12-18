//! # MVP Link – mobil FFI (C ABI + JNI)
//!
//! Ez a crate ágyazza be az MVP Link szervert (`mvp-link-server`) egy Android
//! alkalmazásba. Két felületet exportál, mindkettő **pánikbiztos**: a
//! `catch_unwind` réteg miatt semmilyen Rust-pánik nem tud átjutni az FFI
//! határon (az Android folyamat nem hal el tőle).
//!
//! ## C ABI
//!
//! Minden függvény egy heap-re allokált, NUL-lal lezárt UTF-8 JSON karakterláncot
//! ad vissza. A hívó felelőssége a felszabadítás [`mvp_link_free_string`]-gel.
//! A pointer soha nem `NULL`.
//!
//! | Függvény | Visszatérés |
//! |---|---|
//! | `mvp_link_start(shared_dir, device_name, port)` | `{"ok":bool,"error":string\|null,"status":{…}}` |
//! | `mvp_link_stop()` | ugyanaz a boríték |
//! | `mvp_link_regenerate_code()` | ugyanaz a boríték |
//! | `mvp_link_disconnect_client()` | ugyanaz a boríték |
//! | `mvp_link_get_status()` | `{"running":bool,"otp_code":string\|null,"otp_expires_in_secs":szám,"connected_client":string\|null,"ip_addresses":[string],"port":szám}` |
//!
//! * `port = 0` → az operációs rendszer választ szabad portot; az tényleges
//!   port a `status.port` mezőben jelenik meg.
//! * A `device_name` üres értéke esetén a szerver az `MVP-Link Phone` nevet
//!   használja.
//! * A `mvp_link_start` hívása egy már futó szervert leállít és az új
//!   beállításokkal indít újat (nem hiba a dupla indítás).
//! * `mvp_link_regenerate_code` / `mvp_link_disconnect_client` kikapcsolt
//!   elérhetőség mellett `{"ok":false,"error":"…"}` borítékot adnak.
//! * `mvp_link_disconnect_client` akkor is `ok`, ha éppen nincs csatlakozott
//!   kliens (a `status.connected_client` `null` marad).
//!
//! A `shared_dir` egy létező, valódi könyvtár útvonala kell legyen; a szerver
//! semmit nem ér el rajta kívül (lásd `mvp-link-core::fs`).
//!
//! ## JNI (`com.mvp_link.NativeBridge`)
//!
//! A Kotlin réteg ugyanezeket a műveleteket éri el a `NativeBridge` osztályon
//! keresztül; a natív metódusok szintén JSON karakterláncot adnak vissza:
//!
//! * `Java_com_mvp_link_NativeBridge_nativeStart(sharedDir, deviceName, port)`
//! * `Java_com_mvp_link_NativeBridge_nativeStop()`
//! * `Java_com_mvp_link_NativeBridge_nativeGetStatus()`
//! * `Java_com_mvp_link_NativeBridge_nativeRegenerateCode()`
//! * `Java_com_mvp_link_NativeBridge_nativeDisconnectClient()`
//!
//! A JNI specifikáció szerint azonban a csomagnév aláhúzását a szimbólumnévben
//! `_1`-re kell kódolni, ezért a JVM valójában a
//! `Java_com_mvp_1link_NativeBridge_*` neveket keresi. Ugyanezeket a
//! függvényeket ezért ezeken a mangolt neveken is exportáljuk (a fenti,
//! olvasható alakok változatlanul megmaradnak); a JVM a mangolt szimbólumot
//! találja meg és hívja.
//!
//! A JNI-oldalon a `jni` crate `ThrowRuntimeExAndDefault` hibapolitikája
//! gondoskodik arról, hogy a JNI-szintű hiba vagy pánik `RuntimeException`
//! formájában, ne összeomlásként érkezzen a JVM-be; a saját műveleteinket ezen
//! felül külön `catch_unwind` is védi.
//!
//! ## Állapot és szálbiztosság
//!
//! Egyszerre legfeljebb egy szerver fut (a `SERVER` globális `Mutex` alatt).
//! A műveletek bármely szálról hívhatók; egy saját, lustán létrehozott Tokio
//! runtime futtatja a szerver aszinkron feladatait. A munkamenet-token és a
//! párosító kód csak a memóriában él, a szerver leállításakor megsemmisül.

use std::any::Any;
use std::ffi::{CStr, CString, c_char};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicU16, Ordering};
use std::sync::{Mutex, MutexGuard, OnceLock};

use jni::EnvUnowned;
use jni::objects::{JClass, JString};
use jni::sys::jint;
use mvp_link_server::ServerHandle;
use serde::{Deserialize, Serialize};
use tokio::runtime::Runtime;

/// Port akkor és csak akkor `0`, ha még soha nem indult sikeresen szerver.
static LAST_PORT: AtomicU16 = AtomicU16::new(0);

/// Az egyetlen aktív (vagy éppen leállított) szerver példány.
static SERVER: Mutex<Option<ServerHandle>> = Mutex::new(None);

/// A szerver aszinkron feladatait futtató Tokio runtime.
static RUNTIME: OnceLock<Result<Runtime, String>> = OnceLock::new();

/// A `mvp_link_get_status` és a válaszborítékok `status` mezőjének sémája.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatusJson {
    /// Fut-e a szerver (be van-e kapcsolva az elérhetőség)?
    pub running: bool,
    /// Az aktuálisan érvényes, egyszer használatos 6 jegyű kód.
    pub otp_code: Option<String>,
    /// Hány másodpercig érvényes még a kód (0, ha nincs érvényes kód).
    pub otp_expires_in_secs: u64,
    /// A csatlakozott kliens neve, vagy `None`, ha nincs munkamenet.
    pub connected_client: Option<String>,
    /// A helyi hálózati IPv4/IPv6 címek szövegként (ahol a telefon elérhető).
    pub ip_addresses: Vec<String>,
    /// A szerver által használt TCP port.
    pub port: u16,
}

/// A `mvp_link_start` / `stop` / `regenerate_code` / `disconnect_client`
/// válaszának borítéka.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActionResultJson {
    pub ok: bool,
    pub error: Option<String>,
    pub status: StatusJson,
}

/// Tartalék válasz arra az esetre, ha egy művelet pánikba futna.
const FALLBACK_STATUS: &str = r#"{"running":false,"otp_code":null,"otp_expires_in_secs":0,"connected_client":null,"ip_addresses":[],"port":0}"#;

/// Ugyanaz műveleti borítékban (a `status` a [`FALLBACK_STATUS`] séma szerinti).
const FALLBACK_ACTION: &str = r#"{"ok":false,"error":"Váratlan belső hiba történt az MVP Link natív rétegében.","status":{"running":false,"otp_code":null,"otp_expires_in_secs":0,"connected_client":null,"ip_addresses":[],"port":0}}"#;

// ---------------------------------------------------------------------------
// Belső segítők
// ---------------------------------------------------------------------------

/// A megosztott Tokio runtime (első híváskor jön létre).
fn runtime() -> Result<&'static Runtime, String> {
    RUNTIME
        .get_or_init(|| {
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .thread_name("mvp-link-mobile-net")
                .enable_all()
                .build()
                .map_err(|err| format!("A Tokio runtime nem hozható létre: {err}"))
        })
        .as_ref()
        .map_err(Clone::clone)
}

fn lock_server() -> MutexGuard<'static, Option<ServerHandle>> {
    SERVER.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn stopped_status(port: u16) -> StatusJson {
    StatusJson {
        running: false,
        otp_code: None,
        otp_expires_in_secs: 0,
        connected_client: None,
        ip_addresses: Vec::new(),
        port,
    }
}

fn running_server(server: &Option<ServerHandle>) -> Result<&ServerHandle, String> {
    match server.as_ref() {
        Some(handle) if handle.is_running() => Ok(handle),
        _ => Err("Az MVP Link elérhetőség ki van kapcsolva.".to_string()),
    }
}

fn action_error(message: impl Into<String>) -> ActionResultJson {
    ActionResultJson {
        ok: false,
        error: Some(message.into()),
        status: get_status(),
    }
}

fn panic_text(payload: &(dyn Any + Send)) -> String {
    if let Some(text) = payload.downcast_ref::<&str>() {
        (*text).to_string()
    } else if let Some(text) = payload.downcast_ref::<String>() {
        text.clone()
    } else {
        "ismeretlen pánik".to_string()
    }
}

/// Lefuttatja `f`-et, és pánik esetén `fallback`-et ad vissza. Semmilyen pánik
/// nem jut ki az FFI határon túlra.
fn catch_json<F: FnOnce() -> String>(fallback: &'static str, f: F) -> String {
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(json) => json,
        Err(payload) => {
            tracing::error!(
                "mvp-link-mobile-ffi: pánik az FFI határon: {}",
                panic_text(payload.as_ref())
            );
            fallback.to_string()
        }
    }
}

fn serialize_status(status: &StatusJson) -> String {
    serde_json::to_string(status).unwrap_or_else(|_| FALLBACK_STATUS.to_string())
}

fn serialize_action(result: &ActionResultJson) -> String {
    serde_json::to_string(result).unwrap_or_else(|_| FALLBACK_ACTION.to_string())
}

/// A JNI `jint` portértéket `u16`-ra alakítja; tartományon kívül hibát ad.
fn port_from_jint(port: jint) -> Result<u16, String> {
    u16::try_from(port).map_err(|_| "A port 0 és 65535 közötti egész szám legyen.".to_string())
}

/// Egy `*const c_char` paramétert UTF-8 `String`-gé alakít. `NULL` vagy
/// érvénytelen UTF-8 esetén magyar nyelvű hibaüzenetet ad.
///
/// # Safety
/// Ha `ptr` nem `NULL`, érvényes, NUL-lal lezárt karakterláncra kell mutatnia
/// a hívás teljes ideje alatt.
unsafe fn c_string_arg(ptr: *const c_char, name: &str) -> Result<String, String> {
    if ptr.is_null() {
        return Err(format!("A(z) „{name}” paraméter nem lehet NULL."));
    }
    // SAFETY: a hívó szerződése szerint `ptr` érvényes, NUL-lal lezárt string.
    let cstr = unsafe { CStr::from_ptr(ptr) };
    cstr.to_str()
        .map(str::to_string)
        .map_err(|_| format!("A(z) „{name}” paraméter nem érvényes UTF-8 szöveg."))
}

/// A JSON válaszból NUL-lal lezárt, heap-re allokált C karakterláncot készít.
/// A beágyazott NUL bájtokat szóközre cseréli, így az allokáció nem bukhat el.
fn into_c_string(json: String) -> *mut c_char {
    let cleaned: String = json
        .chars()
        .map(|ch| if ch == '\0' { ' ' } else { ch })
        .collect();
    match CString::new(cleaned) {
        Ok(text) => text.into_raw(),
        // Elméletileg elérhetetlen a tisztítás után; biztonsági háló.
        Err(_) => CString::new(FALLBACK_ACTION)
            .expect("a tartalék JSON nem tartalmaz NUL bájtot")
            .into_raw(),
    }
}

// ---------------------------------------------------------------------------
// Vezérlési réteg (Rust API, a C ABI és a JNI is ezt hívja)
// ---------------------------------------------------------------------------

/// A szerver aktuális állapota (soha nem pánikol, és nem függ az elérhetőségtől).
pub fn get_status() -> StatusJson {
    let guard = lock_server();
    match guard.as_ref() {
        Some(server) if server.is_running() => StatusJson {
            running: true,
            otp_code: server.current_code(),
            otp_expires_in_secs: server.code_expires_in_secs().unwrap_or(0),
            connected_client: server.connected_client(),
            ip_addresses: server.ip_addresses().iter().map(ToString::to_string).collect(),
            port: server.port(),
        },
        Some(server) => stopped_status(server.port()),
        None => stopped_status(LAST_PORT.load(Ordering::SeqCst)),
    }
}

/// Elindítja (vagy újraindítja) a szervert a megadott megosztott mappával.
///
/// `port = 0` esetén szabad portot választ az operációs rendszer. Ha már fut
/// szerver, előbb azt leállítja, majd az új beállításokkal indít.
pub fn start(shared_dir: &str, device_name: &str, port: u16) -> ActionResultJson {
    let result = (|| -> Result<(), String> {
        let runtime = runtime()?;
        let shared_dir = shared_dir.trim();
        if shared_dir.is_empty() {
            return Err("A megosztott mappa útvonala nem lehet üres.".to_string());
        }

        let mut guard = lock_server();
        // Egy új indítás mindig lecseréli az előző példányt.
        if let Some(previous) = guard.take() {
            runtime.block_on(previous.stop());
        }

        let handle = runtime
            .block_on(ServerHandle::start(
                shared_dir,
                device_name.trim().to_string(),
                port,
            ))
            .map_err(|err| format!("Az MVP Link szerver nem indítható: {err}"))?;
        LAST_PORT.store(handle.port(), Ordering::SeqCst);
        *guard = Some(handle);
        Ok(())
    })();

    match result {
        Ok(()) => ActionResultJson {
            ok: true,
            error: None,
            status: get_status(),
        },
        Err(message) => action_error(message),
    }
}

/// Kikapcsolja az elérhetőséget: a szerver leáll, a kód és a token törlődik.
/// Ha éppen nem fut szerver, a hívás sikeres és nem csinál semmit.
pub fn stop() -> ActionResultJson {
    let result = (|| -> Result<(), String> {
        let runtime = runtime()?;
        let mut guard = lock_server();
        if let Some(server) = guard.take() {
            runtime.block_on(server.stop());
        }
        Ok(())
    })();

    match result {
        Ok(()) => ActionResultJson {
            ok: true,
            error: None,
            status: get_status(),
        },
        Err(message) => action_error(message),
    }
}

/// Új, egyszer használatos 6 jegyű kódot generál (a zárolást is feloldja).
pub fn regenerate_code() -> ActionResultJson {
    let result = (|| -> Result<(), String> {
        let guard = lock_server();
        let server = running_server(&guard)?;
        server.regenerate_code();
        Ok(())
    })();

    match result {
        Ok(()) => ActionResultJson {
            ok: true,
            error: None,
            status: get_status(),
        },
        Err(message) => action_error(message),
    }
}

/// Bontja az aktív kliens munkamenetét (`Disconnected` esemény
/// `disconnected_by_host` okkal). Ha nincs csatlakozott kliens, a hívás akkor
/// is sikeres.
pub fn disconnect_client() -> ActionResultJson {
    let result = (|| -> Result<(), String> {
        let guard = lock_server();
        let server = running_server(&guard)?;
        let _ = server.disconnect();
        Ok(())
    })();

    match result {
        Ok(()) => ActionResultJson {
            ok: true,
            error: None,
            status: get_status(),
        },
        Err(message) => action_error(message),
    }
}

// ---------------------------------------------------------------------------
// C ABI
// ---------------------------------------------------------------------------

/// Elindítja a szervert. Visszatérés: JSON boríték (`{"ok":…,"error":…,"status":{…}}`),
/// amelyet [`mvp_link_free_string`]-gel kell felszabadítani.
///
/// # Safety
/// `shared_dir` és `device_name` vagy `NULL`, vagy érvényes, NUL-lal lezárt
/// UTF-8 karakterlánc.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mvp_link_start(
    shared_dir: *const c_char,
    device_name: *const c_char,
    port: u16,
) -> *mut c_char {
    let json = catch_json(FALLBACK_ACTION, || {
        let result = (|| -> ActionResultJson {
            // SAFETY: a függvény dokumentált szerződése szerint a pointerek érvényesek.
            let shared_dir = match unsafe { c_string_arg(shared_dir, "shared_dir") } {
                Ok(value) => value,
                Err(message) => return action_error(message),
            };
            // SAFETY: ugyanaz, mint fentebb.
            let device_name = match unsafe { c_string_arg(device_name, "device_name") } {
                Ok(value) => value,
                Err(message) => return action_error(message),
            };
            start(&shared_dir, &device_name, port)
        })();
        serialize_action(&result)
    });
    into_c_string(json)
}

/// Leállítja a szervert (elérhetőség kikapcsolása). Visszatérés: JSON boríték.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mvp_link_stop() -> *mut c_char {
    let json = catch_json(FALLBACK_ACTION, || serialize_action(&stop()));
    into_c_string(json)
}

/// Visszaadja a szerver állapotát JSON-ban:
/// `{"running":…,"otp_code":…,"otp_expires_in_secs":…,"connected_client":…,"ip_addresses":[…],"port":…}`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mvp_link_get_status() -> *mut c_char {
    let json = catch_json(FALLBACK_STATUS, || serialize_status(&get_status()));
    into_c_string(json)
}

/// Új párosító kódot generál. Visszatérés: JSON boríték.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mvp_link_regenerate_code() -> *mut c_char {
    let json = catch_json(FALLBACK_ACTION, || serialize_action(&regenerate_code()));
    into_c_string(json)
}

/// Bontja a csatlakozott kliens munkamenetét. Visszatérés: JSON boríték.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mvp_link_disconnect_client() -> *mut c_char {
    let json = catch_json(FALLBACK_ACTION, || serialize_action(&disconnect_client()));
    into_c_string(json)
}

/// Felszabadítja a fenti függvények által visszaadott karakterláncot.
/// `NULL` pointerre biztonságos, ilyenkor nem tesz semmit.
///
/// # Safety
/// `ptr` vagy `NULL`, vagy pontosan egyszer kell felszabadítani, és csakis
/// ezen függvények egyikének visszatérési értéke lehet.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mvp_link_free_string(ptr: *mut c_char) {
    if ptr.is_null() {
        return;
    }
    // SAFETY: a hívó szerződése szerint `ptr` innen származó, még nem
    // felszabadított pointer.
    let _ = catch_unwind(AssertUnwindSafe(|| unsafe {
        drop(CString::from_raw(ptr));
    }));
}

// ---------------------------------------------------------------------------
// JNI – com.mvp_link.NativeBridge
// ---------------------------------------------------------------------------

/// `NativeBridge.nativeStart(sharedDir: String, deviceName: String, port: Int): String`
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_mvp_link_NativeBridge_nativeStart<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    shared_dir: JString<'local>,
    device_name: JString<'local>,
    port: jint,
) -> JString<'local> {
    unowned_env
        .with_env(|env| -> jni::errors::Result<JString<'local>> {
            let shared_dir = shared_dir.try_to_string(env)?;
            let device_name = device_name.try_to_string(env)?;
            let json = catch_json(FALLBACK_ACTION, || {
                let result = match port_from_jint(port) {
                    Ok(port) => start(&shared_dir, &device_name, port),
                    Err(message) => action_error(message),
                };
                serialize_action(&result)
            });
            JString::from_str(env, json)
        })
        .resolve::<jni::errors::ThrowRuntimeExAndDefault>()
}

/// `NativeBridge.nativeStop(): String`
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_mvp_link_NativeBridge_nativeStop<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
) -> JString<'local> {
    unowned_env
        .with_env(|env| -> jni::errors::Result<JString<'local>> {
            let json = catch_json(FALLBACK_ACTION, || serialize_action(&stop()));
            JString::from_str(env, json)
        })
        .resolve::<jni::errors::ThrowRuntimeExAndDefault>()
}

/// `NativeBridge.nativeGetStatus(): String`
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_mvp_link_NativeBridge_nativeGetStatus<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
) -> JString<'local> {
    unowned_env
        .with_env(|env| -> jni::errors::Result<JString<'local>> {
            let json = catch_json(FALLBACK_STATUS, || serialize_status(&get_status()));
            JString::from_str(env, json)
        })
        .resolve::<jni::errors::ThrowRuntimeExAndDefault>()
}

/// `NativeBridge.nativeRegenerateCode(): String`
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_mvp_link_NativeBridge_nativeRegenerateCode<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
) -> JString<'local> {
    unowned_env
        .with_env(|env| -> jni::errors::Result<JString<'local>> {
            let json = catch_json(FALLBACK_ACTION, || serialize_action(&regenerate_code()));
            JString::from_str(env, json)
        })
        .resolve::<jni::errors::ThrowRuntimeExAndDefault>()
}

/// `NativeBridge.nativeDisconnectClient(): String`
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_mvp_link_NativeBridge_nativeDisconnectClient<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
) -> JString<'local> {
    unowned_env
        .with_env(|env| -> jni::errors::Result<JString<'local>> {
            let json = catch_json(FALLBACK_ACTION, || serialize_action(&disconnect_client()));
            JString::from_str(env, json)
        })
        .resolve::<jni::errors::ThrowRuntimeExAndDefault>()
}

// ---------------------------------------------------------------------------
// JNI – a JVM által ténylegesen keresett, mangolt szimbólumnevek
// ---------------------------------------------------------------------------
//
// A JNI specifikáció szerint a natív metódus nevében a csomagnév aláhúzásait
// `_1`-re kell kódolni: a `com.mvp_link.NativeBridge` osztályhoz a
// `Java_com_mvp_1link_NativeBridge_*` szimbólum tartozik. A JVM kizárólag
// ezeket keresi (a `Java_com_mvp_link_*` alakot nem próbálja ki), ezért a
// fenti, a specifikációban szereplő nevű exportok mellett ezeket a rövid
// átirányítókat is exportáljuk. Mindkettő ugyanazt a megvalósítást hívja.

/// `com.mvp_link.NativeBridge.nativeStart` – mangolt JNI név.
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_mvp_1link_NativeBridge_nativeStart<'local>(
    env: EnvUnowned<'local>,
    class: JClass<'local>,
    shared_dir: JString<'local>,
    device_name: JString<'local>,
    port: jint,
) -> JString<'local> {
    Java_com_mvp_link_NativeBridge_nativeStart(env, class, shared_dir, device_name, port)
}

/// `com.mvp_link.NativeBridge.nativeStop` – mangolt JNI név.
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_mvp_1link_NativeBridge_nativeStop<'local>(
    env: EnvUnowned<'local>,
    class: JClass<'local>,
) -> JString<'local> {
    Java_com_mvp_link_NativeBridge_nativeStop(env, class)
}

/// `com.mvp_link.NativeBridge.nativeGetStatus` – mangolt JNI név.
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_mvp_1link_NativeBridge_nativeGetStatus<'local>(
    env: EnvUnowned<'local>,
    class: JClass<'local>,
) -> JString<'local> {
    Java_com_mvp_link_NativeBridge_nativeGetStatus(env, class)
}

/// `com.mvp_link.NativeBridge.nativeRegenerateCode` – mangolt JNI név.
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_mvp_1link_NativeBridge_nativeRegenerateCode<'local>(
    env: EnvUnowned<'local>,
    class: JClass<'local>,
) -> JString<'local> {
    Java_com_mvp_link_NativeBridge_nativeRegenerateCode(env, class)
}

/// `com.mvp_link.NativeBridge.nativeDisconnectClient` – mangolt JNI név.
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_mvp_1link_NativeBridge_nativeDisconnectClient<'local>(
    env: EnvUnowned<'local>,
    class: JClass<'local>,
) -> JString<'local> {
    Java_com_mvp_link_NativeBridge_nativeDisconnectClient(env, class)
}

// ---------------------------------------------------------------------------
// Tesztek
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    /// A tesztek ugyanazt a globális szervert használják, ezért sorban futnak.
    static TEST_LOCK: Mutex<()> = Mutex::new(());

    fn serial() -> MutexGuard<'static, ()> {
        TEST_LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn status_keys_present(value: &Value) {
        for key in [
            "running",
            "otp_code",
            "otp_expires_in_secs",
            "connected_client",
            "ip_addresses",
            "port",
        ] {
            assert!(value.get(key).is_some(), "hiányzó kulcs: {key}");
        }
        assert_eq!(value.as_object().map(|obj| obj.len()), Some(6));
    }

    #[test]
    fn status_while_stopped_has_the_exact_schema() {
        let _guard = serial();
        let _ = stop();
        let json = serialize_status(&get_status());
        let value: Value = serde_json::from_str(&json).expect("érvényes JSON");
        status_keys_present(&value);
        assert_eq!(value["running"], Value::Bool(false));
        assert!(value["otp_code"].is_null());
        assert_eq!(value["otp_expires_in_secs"], 0);
        assert!(value["connected_client"].is_null());
        assert!(value["ip_addresses"].as_array().expect("tömb").is_empty());
    }

    #[test]
    fn regenerate_and_disconnect_fail_while_stopped() {
        let _guard = serial();
        let _ = stop();
        let regen = regenerate_code();
        assert!(!regen.ok);
        assert!(regen.error.is_some());
        assert!(!regen.status.running);
        let disconnect = disconnect_client();
        assert!(!disconnect.ok);
        assert!(disconnect.error.is_some());
    }

    #[test]
    fn start_rejects_missing_or_empty_directory() {
        let _guard = serial();
        let _ = stop();
        let empty = start("   ", "Teszt", 0);
        assert!(!empty.ok);
        assert!(empty.error.is_some());
        assert!(!empty.status.running);

        let missing_dir = std::env::temp_dir().join("mvp-link-does-not-exist-xyz");
        let missing = start(&missing_dir.to_string_lossy(), "Teszt", 0);
        assert!(!missing.ok);
        assert!(missing.error.is_some());
        assert!(!missing.status.running);
        let _ = stop();
    }

    #[test]
    fn full_lifecycle_through_the_driver_layer() {
        let _guard = serial();
        let dir = tempfile::tempdir().expect("tempdir");
        let dir_text = dir.path().to_string_lossy().to_string();

        // Indítás efemer porton.
        let started = start(&dir_text, "  Teszt telefon  ", 0);
        assert!(started.ok, "indítás sikertelen: {:?}", started.error);
        assert!(started.error.is_none());
        assert!(started.status.running);
        let code = started.status.otp_code.clone().expect("kód");
        assert_eq!(code.len(), 6);
        assert!(code.bytes().all(|b| b.is_ascii_digit()));
        assert!(started.status.otp_expires_in_secs > 0);
        assert!(started.status.connected_client.is_none());
        let port = started.status.port;
        assert_ne!(port, 0, "efemer portot kellett kapnunk");

        // A get_status ugyanazt látja, és a port a LAST_PORT-ba került.
        let status = get_status();
        assert_eq!(status, started.status);
        assert_eq!(LAST_PORT.load(Ordering::SeqCst), port);

        // Új kód generálása.
        let regenerated = regenerate_code();
        assert!(regenerated.ok);
        let new_code = regenerated.status.otp_code.clone().expect("új kód");
        assert_eq!(new_code.len(), 6);

        // Kliens bontása: nincs kliens, de a hívás akkor is sikeres.
        let disconnected = disconnect_client();
        assert!(disconnected.ok);
        assert!(disconnected.status.connected_client.is_none());

        // Újraindítás: új szerver példány, új port, a régi leáll.
        let restarted = start(&dir_text, "Második telefon", 0);
        assert!(restarted.ok, "újraindítás sikertelen: {:?}", restarted.error);
        assert!(restarted.status.running);
        assert_ne!(restarted.status.port, port);
        let second_port = restarted.status.port;
        assert_eq!(LAST_PORT.load(Ordering::SeqCst), second_port);

        // Leállítás: minden elérhetetlen, a kód eltűnik.
        let stopped = stop();
        assert!(stopped.ok);
        assert!(!stopped.status.running);
        assert!(stopped.status.otp_code.is_none());
        assert_eq!(stopped.status.otp_expires_in_secs, 0);
        assert!(stopped.status.connected_client.is_none());
        assert_eq!(stopped.status.port, second_port);

        // A leállítás idempotens.
        let stopped_again = stop();
        assert!(stopped_again.ok);
        assert!(!stopped_again.status.running);
    }

    #[test]
    fn port_conversion_accepts_only_u16_range() {
        assert_eq!(port_from_jint(0), Ok(0));
        assert_eq!(port_from_jint(47_123), Ok(47_123));
        assert_eq!(port_from_jint(65_535), Ok(65_535));
        assert!(port_from_jint(-1).is_err());
        assert!(port_from_jint(65_536).is_err());
    }

    #[test]
    fn panic_text_extracts_str_and_string_payloads() {
        let from_str = catch_unwind(|| panic!("statikus üzenet")).unwrap_err();
        assert_eq!(panic_text(from_str.as_ref()), "statikus üzenet");
        let from_string = catch_unwind(|| panic!("dinamikus {}", 42)).unwrap_err();
        assert_eq!(panic_text(from_string.as_ref()), "dinamikus 42");
        let other = catch_unwind(|| std::panic::panic_any(7u32)).unwrap_err();
        assert_eq!(panic_text(other.as_ref()), "ismeretlen pánik");
    }

    #[test]
    fn catch_json_returns_the_fallback_on_panic() {
        let json = catch_json(FALLBACK_STATUS, || panic!("teszt pánik"));
        assert_eq!(json, FALLBACK_STATUS);
        let value: Value = serde_json::from_str(&json).expect("a tartalék érvényes JSON");
        status_keys_present(&value);
        assert_eq!(value["running"], Value::Bool(false));

        let action = catch_json(FALLBACK_ACTION, || panic!("teszt pánik"));
        let value: Value = serde_json::from_str(&action).expect("a tartalék érvényes JSON");
        assert_eq!(value["ok"], Value::Bool(false));
        assert!(value["error"].is_string());
        status_keys_present(&value["status"]);

        // Pánik nélkül a saját eredményt adja vissza.
        assert_eq!(catch_json(FALLBACK_STATUS, || "saját".to_string()), "saját");
    }

    #[test]
    fn into_c_string_replaces_interior_nul_bytes() {
        let ptr = into_c_string("a\0b".to_string());
        assert!(!ptr.is_null());
        // SAFETY: a pointer az előbb létrehozott, NUL-lal lezárt string.
        let text = unsafe { CStr::from_ptr(ptr) }.to_str().unwrap().to_string();
        assert_eq!(text, "a b");
        // SAFETY: a pointer a `into_c_string`-ből származik, még nincs felszabadítva.
        unsafe { mvp_link_free_string(ptr) };
    }

    #[test]
    fn c_abi_round_trip_start_status_regenerate_stop() {
        let _guard = serial();
        let _ = stop();
        let dir = tempfile::tempdir().expect("tempdir");
        let dir_c = CString::new(dir.path().to_string_lossy().as_bytes()).expect("útvonal");
        let name_c = CString::new("C ABI telefon").expect("név");

        // SAFETY: minden pointer érvényes, NUL-lal lezárt string; a visszaadott
        // pointereket párosával felszabadítjuk.
        unsafe {
            // NULL paraméter → hiba boríték, nem összeomlás.
            let null_ptr = mvp_link_start(std::ptr::null(), name_c.as_ptr(), 0);
            assert!(!null_ptr.is_null());
            let null_text = CStr::from_ptr(null_ptr).to_str().unwrap().to_string();
            mvp_link_free_string(null_ptr);
            let null_value: Value = serde_json::from_str(&null_text).expect("JSON");
            assert_eq!(null_value["ok"], Value::Bool(false));
            assert!(null_value["error"].as_str().is_some_and(|e| e.contains("shared_dir")));
            assert_eq!(null_value["status"]["running"], Value::Bool(false));

            // Indítás efemer porton.
            let start_ptr = mvp_link_start(dir_c.as_ptr(), name_c.as_ptr(), 0);
            assert!(!start_ptr.is_null());
            let start_text = CStr::from_ptr(start_ptr).to_str().unwrap().to_string();
            mvp_link_free_string(start_ptr);
            let start_value: Value = serde_json::from_str(&start_text).expect("JSON");
            assert_eq!(start_value["ok"], Value::Bool(true), "{start_text}");
            assert!(start_value["error"].is_null());
            status_keys_present(&start_value["status"]);
            assert_eq!(start_value["status"]["running"], Value::Bool(true));
            let otp = start_value["status"]["otp_code"].as_str().expect("kód");
            assert_eq!(otp.len(), 6);
            let port = start_value["status"]["port"].as_u64().expect("port");
            assert_ne!(port, 0);

            // get_status.
            let status_ptr = mvp_link_get_status();
            assert!(!status_ptr.is_null());
            let status_text = CStr::from_ptr(status_ptr).to_str().unwrap().to_string();
            mvp_link_free_string(status_ptr);
            let status_value: Value = serde_json::from_str(&status_text).expect("JSON");
            status_keys_present(&status_value);
            assert_eq!(status_value["running"], Value::Bool(true));
            assert_eq!(status_value["port"].as_u64(), Some(port));

            // regenerate.
            let regen_ptr = mvp_link_regenerate_code();
            let regen_text = CStr::from_ptr(regen_ptr).to_str().unwrap().to_string();
            mvp_link_free_string(regen_ptr);
            let regen_value: Value = serde_json::from_str(&regen_text).expect("JSON");
            assert_eq!(regen_value["ok"], Value::Bool(true));
            assert_eq!(regen_value["status"]["running"], Value::Bool(true));

            // disconnect (nincs kliens, de ok).
            let disc_ptr = mvp_link_disconnect_client();
            let disc_text = CStr::from_ptr(disc_ptr).to_str().unwrap().to_string();
            mvp_link_free_string(disc_ptr);
            let disc_value: Value = serde_json::from_str(&disc_text).expect("JSON");
            assert_eq!(disc_value["ok"], Value::Bool(true));

            // stop.
            let stop_ptr = mvp_link_stop();
            let stop_text = CStr::from_ptr(stop_ptr).to_str().unwrap().to_string();
            mvp_link_free_string(stop_ptr);
            let stop_value: Value = serde_json::from_str(&stop_text).expect("JSON");
            assert_eq!(stop_value["ok"], Value::Bool(true));
            assert_eq!(stop_value["status"]["running"], Value::Bool(false));
            assert!(stop_value["status"]["otp_code"].is_null());

            // A leállított szerver ellen a regenerate hibaborítékot ad.
            let regen_ptr = mvp_link_regenerate_code();
            let regen_text = CStr::from_ptr(regen_ptr).to_str().unwrap().to_string();
            mvp_link_free_string(regen_ptr);
            let regen_value: Value = serde_json::from_str(&regen_text).expect("JSON");
            assert_eq!(regen_value["ok"], Value::Bool(false));
            assert!(regen_value["error"].is_string());

            // NULL felszabadítása biztonságos.
            mvp_link_free_string(std::ptr::null_mut());
        }
    }
}
