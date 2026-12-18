//! # MVP Link – asztali kliens
//!
//! LAN-only, egyszer használatos kóddal párosító fájlküldő kliens (egui/eframe).
//!
//! * A telefonok `_mvplink._tcp.local.` mDNS szolgáltatásként hirdetik magukat,
//!   de a cím (`IP:port`) kézzel is megadható.
//! * A párosítás TLS-en történik: a telefonon megjelenő 6 jegyű kódért cserébe
//!   a kliens egy munkamenet-tokent kap, amely csak a memóriában él.
//! * Fájlböngészés, streamelt feltöltés (gombbal vagy drag & droppal),
//!   letöltés, átnevezés, mappalétrehozás és törlés a telefon megosztott
//!   mappájában; a `Disconnected` eseményeket WebSocketen kapja a kliens.
//!
//! Indítás: `cargo run -p mvp-link-desktop` (vagy a kiadott `mvp-link-desktop`
//! futtatható fájl). Környezeti változóval naplózás: `RUST_LOG=debug`.
//!
//! Windowson a release build grafikus (GUI) alrendszerű, hogy dupla kattintásra
//! ne nyíljon konzolablak; a fejlesztői (debug) build megtartja a konzolt, ahol
//! a naplók (`RUST_LOG`) látszanak.
//!
//! Az ablak ikonja az Android launcher ikonnal közös PNG
//! (`android/app/src/main/res/mipmap-xxxhdpi/ic_launcher.png`), amelyet a
//! binárisba ágyazunk.

// Csak release módban: ne nyíljon parancssor-ablak a GUI mellett.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod client;
mod discovery;
mod state;
mod ui;

use anyhow::Context as _;

fn main() -> anyhow::Result<()> {
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("mvp_link_desktop=info,warn"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .try_init();

    // Az ablak- és tálcaikon ugyanaz a kép, mint az Android launcher ikon
    // (kék négyzet fehér csere-nyilakkal); a PNG-t a repóból ágyazzuk be.
    let icon = eframe::icon_data::from_png_bytes(include_bytes!(
        "../../../android/app/src/main/res/mipmap-xxxhdpi/ic_launcher.png"
    ))
    .context("az MVP Link ikon betöltése sikertelen")?;

    let options = eframe::NativeOptions {
        viewport: eframe::egui::ViewportBuilder::default()
            .with_title("MVP Link")
            .with_icon(std::sync::Arc::new(icon))
            .with_inner_size([1000.0, 700.0])
            .with_min_inner_size([760.0, 540.0]),
        centered: true,
        ..Default::default()
    };

    eframe::run_native(
        "MVP Link",
        options,
        Box::new(|cc| Ok(Box::new(ui::LinkApp::new(cc)))),
    )
    .map_err(|err| anyhow::anyhow!("Az MVP Link ablaka nem nyitható meg: {err}"))
    .context("az asztali kliens indítása sikertelen")?;

    Ok(())
}
