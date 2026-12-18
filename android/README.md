# MVP Link – Android héj

Ez a mappa az MVP Link **telefon oldali** Android alkalmazásának Kotlin héja.
A telefonon maga a Rust szerver fut (`crates/mobile-ffi` → `mvp-link-server` →
`mvp-link-core`), beágyazva az app folyamatába; a Kotlin réteg csak a felületet,
az előtér-szolgáltatást és a natív könyvtár betöltését adja.

Az asztali kliens (`crates/desktop`) ugyanahhoz a szerverhez kapcsolódik
`IP:port` címen (mDNS felfedezéssel vagy kézzel), a telefonon megjelenő 6 jegyű,
egyszer használatos kóddal.

## Mappaszerkezet

```
android/
├── README.md
├── settings.gradle.kts
├── build.gradle.kts
├── gradle.properties
└── app/
    ├── build.gradle.kts
    └── src/main/
        ├── AndroidManifest.xml
        ├── res/
        │   ├── values/strings.xml, values/ic_launcher_background.xml
        │   ├── drawable/ic_launcher_foreground.xml, ic_stat_link.xml
        │   ├── mipmap-anydpi-v26/ic_launcher.xml, ic_launcher_round.xml (adaptív ikon)
        │   └── mipmap-{m,h,xh,xxh,xxxh}dpi/ic_launcher.png (PNG-fallback)
        └── java/com/mvp_link/
            ├── MainActivity.kt       – főképernyő (állapot, kód, cím, beállítások)
            ├── FolderPickerActivity.kt – mappaválasztó a megosztott mappához
            ├── LinkService.kt        – előtér-szolgáltatás, ami a szervert életben tartja
            └── NativeBridge.kt       – a Rust C ABI/JNI burkolója (JSON ↔ adatosztályok)
```

A natív könyvtár helye a csomagban:
`app/src/main/jniLibs/<ABI>/libmvp_link_mobile_ffi.so` (pl. `arm64-v8a`,
`armeabi-v7a`, `x86_64`). Ezt a cargo-ndk állítja elő (lásd lentebb); a mappa
nincs a repóban, fordítás előtt jön létre.

## Követelmények

* Rust (rustup) – a workspace gyökerében ez a projekt már ezzel készült.
* Android SDK: platform 34, build-tools 34.0.0; JDK 17.
* Android NDK r30 (a `build.gradle.kts`-ben nincs megkötve NDK-verzió, csak a
  Rust cross-fordításhoz kell).
* Gradle 8.6 – a wrapper (`gradlew`, `gradlew.bat`, `gradle/wrapper/`) a repóban
  van, első futáskor letölti a disztribúciót.
* Opcionálisan `cargo-ndk`: `cargo install cargo-ndk` (a kézi út lentebb).

## 1. A natív könyvtár fordítása

A `mobile-ffi` crate a workspace tagja, ezért a szokásos `cargo check --workspace`
és `cargo test --workspace` lefedi (a tesztek a gazdagépen, Windows-on futnak, és
a C ABI-t is végigtesztelik). Androidra külön kell cross-fordítani:

```powershell
rustup target add aarch64-linux-android armv7-linux-androideabi x86_64-linux-android
# ANDROID_NDK_HOME a telepített NDK gyökerére mutasson
cargo install cargo-ndk
cargo ndk -t arm64-v8a -t armeabi-v7a -t x86_64 `
  -o android/app/src/main/jniLibs `
  build --release -p mvp-link-mobile-ffi
```

Ez három `.so`-t ír a megfelelő ABI-mappákba. Az `x86_64` az emulátorhoz kell,
az `armeabi-v7a` a régebbi 32 bites készülékekhez (elhagyható, ha nem kell).

`cargo-ndk` nélkül, kézzel ugyanez (Windows-on ez volt kipróbálva, NDK r30-nal):
a targethez állítsd be a megfelelő NDK linkert és az `ar`/`ranlib` eszközöket,
majd fordíts és másolj:

```powershell
$ndk = "$env:LOCALAPPDATA\Android\Sdk\ndk\30.0.16248370"
$bin = "$ndk\toolchains\llvm\prebuilt\windows-x86_64\bin"
$env:CARGO_TARGET_X86_64_LINUX_ANDROID_LINKER = "$bin\x86_64-linux-android26-clang.cmd"
$env:CC_x86_64_linux_android  = "$bin\x86_64-linux-android26-clang.cmd"
$env:AR_x86_64_linux_android  = "$bin\llvm-ar.exe"
$env:RANLIB_x86_64_linux_android = "$bin\llvm-ranlib.exe"
cargo build --release --target x86_64-linux-android -p mvp-link-mobile-ffi
Copy-Item target\x86_64-linux-android\release\libmvp_link_mobile_ffi.so `
  android\app\src\main\jniLibs\x86_64\libmvp_link_mobile_ffi.so
```

(A linker `.cmd` burkoló Windows-on; Linux/macOS alatt a `.cmd` nélküli fájl
kell, és a `prebuilt` alatti host-mappa `linux-x86_64`, illetve `darwin-x86_64`.
Az `aapt`-nak elég a `.so`; a szimbólumok ellenőrzéséhez `llvm-nm -D
--defined-only <so>`.)

32 bites (`armeabi-v7a`) készülékhez ugyanígy, `armv7a-linux-androideabi26-clang`
linkerrel (a régi Redmi 9C / MediaTek ilyen):

```powershell
$env:CARGO_TARGET_ARMV7_LINUX_ANDROIDEABI_LINKER = "$bin\armv7a-linux-androideabi26-clang.cmd"
$env:CC_armv7_linux_androideabi  = "$bin\armv7a-linux-androideabi26-clang.cmd"
$env:AR_armv7_linux_androideabi  = "$bin\llvm-ar.exe"
$env:RANLIB_armv7_linux_androideabi = "$bin\llvm-ranlib.exe"
cargo build --release --target armv7-linux-androideabi -p mvp-link-mobile-ffi
Copy-Item target\armv7-linux-androideabi\release\libmvp_link_mobile_ffi.so `
  android\app\src\main\jniLibs\armeabi-v7a\libmvp_link_mobile_ffi.so
```

Az `arm64-v8a` (a legtöbb mai készülék) a `cargo ndk` paranccsal vagy
`aarch64-linux-android26-clang` linkerrel, `aarch64-linux-android` targettel
ugyanígy készül; ez a három target volt kipróbálva (`aarch64` csak fordításra,
futtatásra nem).

A crate `crate-type = ["cdylib", "rlib"]`, tehát a `cdylib` adja a `.so`-t, az
`rlib` pedig a gazdagépi tesztekhez és beágyazáshoz kell. A `jni` crate
`invocation` funkciója nincs bekapcsolva: a `.so` a JVM által biztosított JNI
függvényeket használja, nem linkel saját JVM-et.

## 2. Az APK fordítása

```powershell
$env:JAVA_HOME = "C:\Program Files\Eclipse Adoptium\jdk-17.0.21.9-hotspot"   # JDK 17
$env:ANDROID_HOME = "$env:LOCALAPPDATA\Android\Sdk"
cd android
.\gradlew.bat --no-daemon assembleDebug
# eredmény: app\build\outputs\apk\debug\app-debug.apk
```

### Ikon

Az app saját ikont használ (a manifest `android:icon` / `android:roundIcon`
bejegyzése): kék (#2D60B8) háttér, rajta fehér, ellentétes irányú nyílpár
(feltöltés/letöltés). Android 8+ alatt adaptív ikon
(`mipmap-anydpi-v26/ic_launcher.xml`, vektoros előtérrel és `monochrome`
réteggel az Android 13-as témázott ikonokhoz), emellett minden sűrűséghez van
PNG-fallback (`mipmap-*/ic_launcher.png`, ugyanazzal a rajzzal generálva). Az
értesítés kis ikonja szintén saját, monokróm vektor (`drawable/ic_stat_link.xml`)
a korábbi `android.R.drawable.stat_sys_upload` helyett. Ugyanezt a 192 px-es
PNG-t ágyazza be az asztali kliens (`crates/desktop/src/main.rs`) az ablak- és
tálcaikonhoz.

A `local.properties` (`sdk.dir=…`) gépenkénti adat; ha nincs, Android Studio
generálja. A rögzített verziók: **Gradle 8.6, AGP 8.4.2, Kotlin 1.9.24,
compileSdk/targetSdk 34, minSdk 26**. Ez a kombó a gépen cache-elt volt és
lefordult; újabb Android Studio/SDK esetén ezek növelhetők (pl. AGP 9.x-hez
a `kotlinOptions` blokk helyett a `kotlin { compilerOptions { … } }` DSL kell).
Az app szándékosan **nem használ AndroidX-et**: csak framework osztályokat
(`Activity`, `Service`, `Notification`, `Handler`) és a platform `org.json`-t,
így nincs külső függőségfordítás. Ha a build `BUILD SUCCESSFUL`, de a
`jniLibs/` mappa hiányzik, az APK natív könyvtár nélkül készül el (a
`System.loadLibrary` csak futáskor bukna el) – ezért érdemes a build után
`unzip -l app-debug.apk | findstr libmvp_link` ellenőrzést futtatni.

## Natív szerződés (C ABI és JNI)

A Rust oldal forrása: `crates/mobile-ffi/src/lib.rs`. Minden export
`catch_unwind`-del védett; a C függvények soha nem adnak vissza `NULL`
pointert, és a JNI hibapolitika (`ThrowRuntimeExAndDefault`) csak akkor dob
`RuntimeException`-t, ha maga a JNI-konverzió hibázik.

| C ABI (`extern "C"`) | JNI (`com.mvp_link.NativeBridge`) | Visszatérés |
|---|---|---|
| `char *mvp_link_start(const char *shared_dir, const char *device_name, uint16_t port)` | `nativeStart(sharedDir, deviceName, port): String` | műveleti boríték |
| `char *mvp_link_stop(void)` | `nativeStop(): String` | műveleti boríték |
| `char *mvp_link_get_status(void)` | `nativeGetStatus(): String` | állapot JSON |
| `char *mvp_link_regenerate_code(void)` | `nativeRegenerateCode(): String` | műveleti boríték |
| `char *mvp_link_disconnect_client(void)` | `nativeDisconnectClient(): String` | műveleti boríték |
| `void mvp_link_free_string(char *ptr)` | – (a JVM kezeli a Stringet) | – |

A JNI szimbólumnevek: a JNI specifikáció a csomagnév aláhúzásait a szimbólumban
`_1`-re kódolja, ezért a `com.mvp_link.NativeBridge` osztályhoz a JVM a
`Java_com_mvp_1link_NativeBridge_nativeStart`, `…_nativeStop`,
`…_nativeGetStatus`, `…_nativeRegenerateCode`, `…_nativeDisconnectClient`
szimbólumokat keresi – **kizárólag ezeket**, a `Java_com_mvp_link_*` alakot nem
próbálja ki. A Rust crate ezért a mangolt (`_1`-es) neveken exportálja a
függvényeket, és emellett – az olvasható megfelelőként – a `Java_com_mvp_link_*`
neveken is (ugyanazt a megvalósítást hívják). A `llvm-nm -D --defined-only`
mindkét ötöst és a hat `mvp_link_*` C függvényt mutatja.

**Műveleti boríték** (`start`, `stop`, `regenerate`, `disconnect`):

```json
{
  "ok": true,
  "error": null,
  "status": { "running": true, "otp_code": "482913", "otp_expires_in_secs": 87,
              "connected_client": null, "ip_addresses": ["192.168.1.25"], "port": 47123 }
}
```

Hiba esetén `"ok": false`, és az `"error"` magyar nyelvű, felhasználónak szánt
üzenetet tartalmaz.

**Állapot JSON** (`get_status`), pontosan hat kulcs:

```json
{
  "running": true,
  "otp_code": "482913",
  "otp_expires_in_secs": 87,
  "connected_client": "MVP-PC (iroda)",
  "ip_addresses": ["192.168.1.25", "10.0.0.7"],
  "port": 47123
}
```

Kikapcsolt állapotban: `running: false`, `otp_code: null`,
`otp_expires_in_secs: 0`, `connected_client: null`, `ip_addresses: []`, a
`port` pedig az utoljára használt port (vagy `0`, ha még soha nem indult).

Viselkedési részletek:

* `port = 0` → az operációs rendszer választ szabad portot; a tényleges port a
  `status.port`-ban látszik.
* Üres `device_name` → a szerver `MVP-Link Phone` nevet használ.
* `start` egy már futó szervert leállít, majd az új beállításokkal indít újat
  (a munkamenet és a régi kód érvénytelenné válik).
* `regenerate_code` és `disconnect_client` kikapcsolt elérhetőség mellett
  `ok: false` borítékot adnak. `disconnect_client` futó szerver mellett akkor
  is `ok`, ha éppen nincs csatlakozott kliens.
* `stop` idempotens; a tokent és a kódot is törli.

A Kotlin `NativeBridge` ezeket a JSON-okat `ServerStatus` / `ActionResult`
adatosztályokká alakítja, és a `System.loadLibrary("mvp_link_mobile_ffi")`
hívást az objektum inicializálásakor végzi.

## Hogyan működik az app

* **Elérhetőség alapértelmezésben KI.** Amíg a felhasználó nem nyomja meg az
  „Elérhetőség bekapcsolása” gombot, nem nyílik figyelő port és nincs mDNS
  hirdetés sem.
* **`MainActivity`** 500 ms-onként a natív rétegtől kérdezi le az állapotot, és
  megjeleníti a 6 jegyű kódot (hármas csoportokban), a hátralévő másodperceket,
  a kliensnek beírandó `IP:port` cím(eke)t és a csatlakozott kliens nevét.
  Innen indítható/állítható le az elérhetőség, kérhető új kód és bontható a
  kliens munkamenete. Az eszköznév és a port csak kikapcsolt állapotban
  szerkeszthető.
* **`LinkService`** előtér-szolgáltatásként (`foregroundServiceType="dataSync"`)
  fut, amíg az elérhetőség be van kapcsolva. Másodpercenként frissíti az
  értesítést (kód + hátralévő idő + cím), és `WifiManager.MulticastLock`-ot tart,
  hogy a Wi-Fi-n érkező mDNS csomagokra a telefon válaszolni tudjon. Ha a
  szolgáltatást a rendszer leállítja, a `onDestroy` leállítja a szervert is.
* **Megosztott mappa:** a beállításokban a „Mappa kiválasztása…” gomb nyitja a
  [`FolderPickerActivity`]t, ahol a telefon valódi mappái között lehet
  navigálni (↑ Fel, Belső tárhely, App mappája, Alapértelmezett, illetve az
  alkönyvtárak listája), és az „Ez a mappa kiválasztása” gombbal lehet
  kijelölni, melyik mappa legyen a megosztott gyökér. A választás a
  `mvp_link_prefs` SharedPreferences-ben (`shared_dir`) mentődik, és az app
  újraindítása után is megmarad; ha a kiválasztott mappa később megszűnik, a
  szerver és a felület automatikusan az alapértelmezett mappára esik vissza.
  A választóban az aktuális mappába a „＋ Új mappa” gombbal új mappa hozható
  létre (névbekérő párbeszéddel; üres név, ponttal kezdődő név, `/` vagy `\`
  jel, illetve már létező név elutasítva magyar üzenettel). Az alkönyvtárak
  sorában a piros „Törlés” gomb – megerősítő kérdés után – az egész mappát a
  tartalmával együtt törli (a kérdés jelzi, ha a mappa nem üres, és ha épp a
  megosztott mappát törölnéd). Ha a megosztott mappát a választóban törlöd, a
  főképernyő és a szerver az alapértelmezett mappára esik vissza.
  A mappaválasztó csak kikapcsolt elérhetőség mellett használható (futás közben
  a gomb letiltott). A Rust szerver **valódi fájlrendszer-útvonalat** vár,
  ezért a választó nem SAF-fát (`content://` URI-t) használ, hanem
  `File.listFiles()`-szel böngészik és abszolút útvonalat ad vissza.
  * **Android 11+ (API 30):** a belső tárhely tetszőleges mappájához a
    „Minden fájlhoz hozzáférés” (`MANAGE_EXTERNAL_STORAGE`) engedély kell. A
    választó tetején sárga sáv jelzi, ha ez hiányzik, és az „Engedélyezés” gomb
    a rendszer saját engedélyező képernyőjére visz (`ACTION_MANAGE_APP_ALL_FILES_ACCESS_PERMISSION`).
    Engedély nélkül az app saját mappája és az alapértelmezett `MVP-Link` mappa
    használható.
  * **Android 8–10 (API 26–29):** a választó `READ_EXTERNAL_STORAGE` +
    `WRITE_EXTERNAL_STORAGE` engedélyt kér; az `<application>`-ön
    `requestLegacyExternalStorage="true"` jelzi a régi tárhelymodellt.
  * Alapértelmezett mappa: `Android/data/com.mvp_link/files/MVP-Link` (az app
    saját külső fájlmappája, nem kér tárolási engedélyt).
  * A szerver semmit nem ér el a kiválasztott mappán kívül (a `..`, abszolút
    utak és szimbolikus linkek kizárva).
* **Port:** alapértelmezett 47123; a mezőbe `0` írva szabad portot választ a
  rendszer (az értesítésben és a felületen a tényleges port látszik).

### Engedélyek (AndroidManifest.xml)

| Engedély | Miért kell |
|---|---|
| `INTERNET` | a TLS szerver figyelő socketje és a kliens kapcsolatok |
| `ACCESS_NETWORK_STATE`, `ACCESS_WIFI_STATE` | hálózati címek lekérdezése |
| `CHANGE_WIFI_MULTICAST_STATE` | mDNS multicast fogadása (`MulticastLock`) |
| `FOREGROUND_SERVICE`, `FOREGROUND_SERVICE_DATA_SYNC` | az elérhetőség életben tartása előtér-szolgáltatásként |
| `POST_NOTIFICATIONS` | az állapotértesítés (rajta a kóddal) megjelenítése Android 13+ alatt |
| `MANAGE_EXTERNAL_STORAGE` | a mappaválasztóval kijelölt tetszőleges belső tárhely-mappa elérése Android 11+ alatt (a rendszer beállításaiban kapcsolható be) |
| `READ_EXTERNAL_STORAGE`, `WRITE_EXTERNAL_STORAGE` (`maxSdkVersion="29"`) | ugyanez Android 8–10 alatt, a régi tárhelymodell szerint |

Az Android 13+ `POST_NOTIFICATIONS` engedélyét az app induláskor kéri; ha a
felhasználó elutasítja, a szerver ettől még működik, csak az értesítés nem
látszik – a kód az appban ilyenkor is ott van.

## Biztonsági jellemzők

* Csak LAN: nincs felhő, fiók vagy internetes függőség; a szerver ahelyett,
  hogy kifelé kapcsolódna, csak figyel és mDNS-en hirdet.
* TLS kötelező minden HTTP-végponton (ephemerális, önaláírt tanúsítvány
  elérhetőségi időszakonként); a párosító kód és a token csak a TLS-csatornán
  belül utazik.
* A 6 jegyű kód 90 másodpercig érvényes, egyszer használható, konstans idejű
  összehasonlítással ellenőrzött; 5 hibás próbálkozás után a párosítás zárolódik.
* A munkamenet-token csak a memóriában él; leállításkor, kliens- vagy
  gazdaoldali bontáskor azonnal érvénytelenné válik, és a csatlakozott kliens
  WebSocketen `Disconnected` eseményt kap.
* `android:allowBackup="false"` – a megosztott mappa és az app adatai nem
  kerülnek automatikus felhőmentésbe.

## Ellenőrzés emulátoron (smoke teszt)

A `tests/android_emulator_smoke.rs` (a workspace gyökerében, `#[ignore]`-olt)
a **valódi, telefonon futó** szerverhez kapcsolódik a gazdagépről `adb forward`
mögött, a telefon képernyőjén megjelenő kóddal:

```powershell
$adb = "$env:LOCALAPPDATA\Android\Sdk\platform-tools\adb.exe"
& $adb -e install -r android\app\build\outputs\apk\debug\app-debug.apk
# az appban: „Elérhetőség bekapcsolása”, majd olvasd le a kijelzett 6 jegyű kódot
& $adb -e forward tcp:47123 tcp:47123

# 1) párosítás + fájlműveletek (feltöltés, letöltés, átnevezés, törlés, traversal)
$env:MVP_LINK_ANDROID_OTP = "<a telefonon látható kód>"
$env:MVP_LINK_ANDROID_PHASE = "files"
cargo test --test android_emulator_smoke -- --ignored --nocapture android_emulator_files_and_pairing

# 2) gazdaoldali bontás: indítsd el, majd a telefonon nyomd meg a „Kliens bontása” gombot
$env:MVP_LINK_ANDROID_OTP = "<friss kód>"
$env:MVP_LINK_ANDROID_PHASE = "ws"
$env:MVP_LINK_ANDROID_EXPECT_REASON = "disconnected_by_host"
cargo test --test android_emulator_smoke -- --ignored --nocapture android_emulator_host_disconnect_event

# 3) elérhetőség kikapcsolása: indítsd el, majd a telefonon az „Elérhetőség kikapcsolása” gombot
$env:MVP_LINK_ANDROID_OTP = "<friss kód>"
$env:MVP_LINK_ANDROID_EXPECT_REASON = "server_stopped"
cargo test --test android_emulator_smoke -- --ignored --nocapture android_emulator_host_disconnect_event
```

A `ws` fázis párosítás után kiírja a `WS_READY` sort, és addig vár, amíg a
telefon el nem küldi a `Disconnected` eseményt (alapból 90 mp, a
`MVP_LINK_ANDROID_WS_WAIT_SECS` csökkenthető), majd ellenőrzi, hogy a régi
tokennal nem lehet többé kérést indítani.

`adb forward` helyett **közvetlen Wi-Fi LAN-on** is futtatható a teszt – ilyenkor
a `MVP_LINK_ANDROID_ADDR` a telefonon kijelzett cím legyen (pl.
`192.168.0.28:47123`), a telefon és a gép pedig ugyanabban a hálózatban van.
Fizikai készüléken (MIUI) a gombokat kézzel kell megnyomni, mert a rendszer az
`adb shell input` koppintásokat blokkolja.

A 6 jegyű kód 90 mp-ig él, ezért a `files` fázis gyorsan lefut (~0,2 mp); ha
lejárna, a telefonon az „Új kód” gombra koppintva újat kell kérni.

## Ellenőrzési állapot és korlátok

* A Rust `mobile-ffi` crate a workspace részeként le van fordítva, és a
  gazdagépi `cargo test -p mvp-link-mobile-ffi` mind a 9 tesztje zöld (köztük a
  teljes C ABI kör: `mvp_link_start` → `get_status` → `regenerate_code` →
  `disconnect_client` → `stop`, NULL paraméter, tartalék JSON pánik esetén).
* **Az APK le van fordítva és ki van próbálva** x86_64 emulátoron (Android 11 /
  API 30, `720×1600`): a natív könyvtár `x86_64-linux-android` targetre készült
  NDK r30-nal, az APK a `jniLibs/x86_64` mappából csomagolja. Az app telepítése,
  a natív hívások, az „Elérhetőség bekapcsolása” (kód + cím + előtér-értesítés),
  az „Új kód”, a „Kliens bontása”, az „Elérhetőség kikapcsolása”, valamint a
  fenti smoke teszt mindhárom fázisa zöld volt.
* **Fizikai készüléken is ki van próbálva:** Redmi 9C (`M2006C3MG`, MediaTek
  MT6765, Android 11 / API 30, MIUI 12.5, 32 bites `armeabi-v7a`). A `.so` az
  `armv7-linux-androideabi` targetre készült (4,4 MB), a csomagban
  `lib/armeabi-v7a/libmvp_link_mobile_ffi.so` néven van. A `files` fázis
  **közvetlen Wi-Fi LAN-on** (`192.168.0.28:47123`, nem `adb forward`-on át)
  zöld: párosítás a telefonon megjelenő kóddal, rossz kód elutasítása,
  traversal-védelem, 1,5 MiB streamelt feltöltés/letöltés SHA-256 egyezéssel,
  átnevezés, törlés. A `disconnected_by_host` és a `server_stopped` eset is
  zöld volt (a „Kliens bontása”, illetve az „Elérhetőség kikapcsolása” gomb
  megnyomása után az esemény azonnal megérkezett, a régi token érvénytelenné
  vált, a port bezárult, az előtér-szolgáltatás leállt).
* **Telepítés MIUI-n:** a `Telepítés USB-ről` fejlesztői kapcsoló bekapcsolása
  után a MIUI a telepítéskor a telefonon egy „Telepítés USB-n keresztül”
  jóváhagyó képernyőt jelenít meg (`com.miui.securitycenter` `AdbInstallActivity`),
  ezt a készüléken el kell fogadni. A `USB-hibakeresés (Biztonsági beállítások)`
  kapcsoló nélkül a MIUI a `adb shell input tap` bevitel-szimulációt is
  blokkolja (`INJECT_EVENTS`), ezért a fizikai készülékes tesztnél a gombokat
  kézzel kell megnyomni.
* **Nem próbált:** `arm64-v8a` futtatás (csak a fordítás zöld), illetve
  Android 13+-os külön engedélykérés (`POST_NOTIFICATIONS` – az emulátor
  API 30-as, a Redmi is API 30-as volt, ahol ez az engedély még nem kell).
* Menet közben kiderült és javítva lett: a `MainActivity` `ScrollView.LayoutParams`
  helyett `FrameLayout.LayoutParams`-ot használ (a `ScrollView` a `FrameLayout`
  leszármazottja), és a JNI szimbólumok a JVM által ténylegesen keresett
  `Java_com_mvp_1link_*` mangolt néven is exportálva vannak.
* Az `android:foregroundServiceType="dataSync"` választás miatt Android 15+
  esetén a rendszer a `dataSync` előtér-szolgáltatások futásidejét korlátozhatja
  (napi több órás keret); hosszú, megszakítás nélküli használatnál érdemes
  lehet később `connectedDevice` típusra váltani a megfelelő
  előfeltétel-engedéllyel.
* **Mappaválasztó:** x86_64 emulátoron (Android 11 / API 30) végigpróbálva:
  a „Mappa kiválasztása…” megnyitja a választót, az „Engedélyezés” gomb a
  rendszer „All files access” képernyőjére visz, engedélyezés után a sárga sáv
  eltűnik, a `Documents/MVP-Share` mappa kiválasztása után a főképernyő és a
  `mvp_link_prefs.xml` is az új útvonalat mutatja, app-újraindítás után is
  megmarad, futó elérhetőség mellett a gomb letiltott. A kiválasztott mappában
  lefuttatott smoke teszt (`files` fázis) zöld lett, és a szerver által
  létrehozott `smoke-<pid>` mappa a kiválasztott mappában jelent meg. A
  kiválasztott mappa törlése után az app az alapértelmezett `MVP-Link` mappára
  állt vissza. Ugyanitt a „＋ Új mappa” létrehozott egy `Teszt` mappát (a
  sor megjelent), a már létező név elutasítva („Már létezik ilyen nevű mappa.”,
  a párbeszéd nyitva maradt), a „Törlés” megerősítő kérdés után törölte a
  `Teszt` mappát, illetve egy nem üres mappát (`Documents/DelTest`, benne
  alkönyvtárral és fájllal) is a teljes tartalmával együtt. Fizikai készüléken (Redmi 9C / MIUI) az `armeabi-v7a` APK
  telepítve van, a mappaválasztó ottani kézi végigpróbálása a felhasználóra vár
  (a MIUI az `adb shell input` koppintásokat blokkolja).
