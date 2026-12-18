//! Stateless protocol helpers shared by the network worker and the UI:
//! endpoint parsing, server error → Hungarian message translation,
//! path joining and human-readable formatting.
//!
//! Nothing in here performs I/O, so everything is unit-tested on any platform.

use std::path::{Path, PathBuf};

use mvp_link_core::protocol::{disconnect_reasons, error_codes, ErrorResponse, DEFAULT_PORT};

/// A parsed `host:port` endpoint of a phone running the MVP Link server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Endpoint {
    pub host: String,
    pub port: u16,
}

impl Endpoint {
    /// Parse user input like `192.168.1.25`, `192.168.1.25:47123`,
    /// `https://192.168.1.25:47123/` or `mvp-pc.local:50000`.
    ///
    /// The server only listens on IPv4, so IPv6 literals are rejected with a
    /// clear message. When no port is given, [`DEFAULT_PORT`] is used.
    pub fn parse(input: &str) -> Result<Self, String> {
        let trimmed = input.trim();
        if trimmed.is_empty() {
            return Err("Adj meg egy címet (pl. 192.168.1.25:47123).".to_string());
        }
        let without_scheme = trimmed
            .strip_prefix("https://")
            .or_else(|| trimmed.strip_prefix("http://"))
            .unwrap_or(trimmed);
        let host_port = without_scheme.trim_end_matches('/');
        if host_port.is_empty() {
            return Err("Hiányzik a cím (IP-cím vagy gépnév).".to_string());
        }
        if host_port.contains('/') || host_port.contains('\\') {
            return Err("A cím csak gépnevet és opcionális portot tartalmazhat (pl. 192.168.1.25:47123).".to_string());
        }
        if host_port.starts_with('[') {
            return Err("Csak IPv4-cím vagy gépnév támogatott (pl. 192.168.1.25).".to_string());
        }

        let (host, port) = match host_port.rsplit_once(':') {
            Some((host, port)) => {
                let port: u16 = port
                    .parse()
                    .map_err(|_| format!("Érvénytelen port: „{port}”. 1 és 65535 közötti szám legyen."))?;
                if port == 0 {
                    return Err("A port nem lehet 0.".to_string());
                }
                (host, port)
            }
            None => (host_port, DEFAULT_PORT),
        };

        if host.is_empty() {
            return Err("Hiányzik a cím (IP-cím vagy gépnév).".to_string());
        }
        if host.contains(':') {
            return Err("Csak IPv4-cím vagy gépnév támogatott (pl. 192.168.1.25).".to_string());
        }
        let valid_host = host
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'));
        if !valid_host {
            return Err("A cím érvénytelen karaktereket tartalmaz.".to_string());
        }
        Ok(Self {
            host: host.to_string(),
            port,
        })
    }

    /// `https://host:port` – base URL of the REST API.
    pub fn base_url(&self) -> String {
        format!("https://{}:{}", self.host, self.port)
    }

    /// `wss://host:port/api/v1/events` – event WebSocket URL.
    pub fn ws_url(&self) -> String {
        format!("wss://{}:{}/api/v1/events", self.host, self.port)
    }

    /// `host:port`, shown in the UI.
    pub fn display(&self) -> String {
        format!("{}:{}", self.host, self.port)
    }
}

/// Translate a server error response into a Hungarian, user-facing message.
///
/// The server always answers with [`ErrorResponse`]; if the body cannot be
/// parsed the HTTP status is used as a fallback.
pub fn translate_error_body(status: u16, body: &str) -> String {
    let parsed = serde_json::from_str::<ErrorResponse>(body).ok();
    let code = parsed.as_ref().map(|e| e.error.as_str()).unwrap_or("");
    match code {
        error_codes::INVALID_CODE => {
            let remaining = parsed
                .as_ref()
                .and_then(|e| e.remaining_attempts)
                .unwrap_or(0);
            format!("Hibás párosító kód. Még {remaining} próbálkozásod van.")
        }
        error_codes::CODE_LOCKED => {
            let retry = parsed
                .as_ref()
                .and_then(|e| e.retry_after_secs)
                .unwrap_or(0);
            format!(
                "Túl sok hibás próbálkozás. A párosítás átmenetileg zárolva. Generálj új kódot a telefonon (újrapróbálható {retry} mp múlva)."
            )
        }
        error_codes::CODE_EXPIRED => {
            "A párosító kód lejárt. Generálj új kódot a telefonon.".to_string()
        }
        error_codes::NO_ACTIVE_CODE => {
            "Nincs érvényes párosító kód. Lehet, hogy már felhasználták vagy lejárt – generálj újat a telefonon.".to_string()
        }
        error_codes::INVALID_CLIENT_NAME => "A gép neve nem lehet üres.".to_string(),
        error_codes::UNAUTHORIZED => {
            "A munkamenet érvénytelen, lejárt vagy visszavonták. Párosíts újra.".to_string()
        }
        error_codes::ROOT_NOT_ALLOWED => {
            "A megosztott gyökérmappa nem törölhető és nem nevezhető át.".to_string()
        }
        error_codes::NOT_FOUND => "A fájl vagy mappa nem található.".to_string(),
        error_codes::ALREADY_EXISTS => {
            "Már létezik ilyen nevű fájl vagy mappa.".to_string()
        }
        error_codes::IS_A_DIRECTORY => {
            "A kijelölt elem egy mappa, nem tölthető le fájlként.".to_string()
        }
        error_codes::NOT_A_DIRECTORY => "A cél nem mappa.".to_string(),
        error_codes::PATH_FORBIDDEN => {
            "A művelet megtagadva: a megosztott mappán kívüli elérés nem engedélyezett."
                .to_string()
        }
        error_codes::INVALID_PATH => {
            "Érvénytelen útvonal vagy fájlnév (a „..”, a perjel és a meghajtóbetűjel nem használható)."
                .to_string()
        }
        error_codes::BAD_REQUEST => {
            "Érvénytelen kérés. Ellenőrizd az adatokat (pl. a mappanevet).".to_string()
        }
        error_codes::INTERNAL_ERROR => {
            "Belső hiba történt a telefonon. Próbáld újra.".to_string()
        }
        error_codes::NOT_FOUND_ENDPOINT | error_codes::METHOD_NOT_ALLOWED => {
            "A telefon nem támogatja ezt a műveletet (esetleg eltérő az alkalmazás verziója)."
                .to_string()
        }
        _ => match status {
            400 => "Érvénytelen kérés.".to_string(),
            401 => "Nincs jogosultság (érvénytelen vagy lejárt munkamenet).".to_string(),
            403 => "A művelet nem engedélyezett.".to_string(),
            404 => "Nem található.".to_string(),
            409 => "Már létezik ilyen nevű elem.".to_string(),
            _ => format!("Váratlan hiba a telefontól (HTTP {status})."),
        },
    }
}

/// Turn a `Disconnected` event reason into a Hungarian message. Unknown
/// reasons fall back to the server-provided message (or a generic text).
pub fn translate_disconnect_reason(reason: &str, server_message: &str) -> String {
    match reason {
        disconnect_reasons::BY_CLIENT => "A kapcsolat bontva.".to_string(),
        disconnect_reasons::BY_HOST => "A telefon bontotta a kapcsolatot.".to_string(),
        disconnect_reasons::AVAILABILITY_OFF | disconnect_reasons::SERVER_STOPPED => {
            "A telefon kikapcsolta az elérhetőséget. A kapcsolat megszűnt, a munkamenet érvénytelen.".to_string()
        }
        disconnect_reasons::SESSION_REPLACED => {
            "Egy másik eszköz párosított a telefonnal, ezért ez a munkamenet megszűnt.".to_string()
        }
        "connection_lost" => server_message.to_string(),
        _ => {
            if server_message.trim().is_empty() {
                "A kapcsolat megszűnt.".to_string()
            } else {
                server_message.to_string()
            }
        }
    }
}

/// Join a remote directory (possibly the root `""`) and a single name with
/// `/`, mirroring the server's relative path convention.
pub fn join_remote(dir: &str, name: &str) -> String {
    let dir = dir.trim_matches('/');
    let name = name.trim_matches('/');
    if dir.is_empty() {
        name.to_string()
    } else if name.is_empty() {
        dir.to_string()
    } else {
        format!("{dir}/{name}")
    }
}

/// Parent of a remote path (`"a/b/c.txt"` → `"a/b"`, `"c.txt"` → `""`).
pub fn parent_of_remote(path: &str) -> String {
    let path = path.trim_matches('/');
    match path.rsplit_once('/') {
        Some((parent, _)) => parent.to_string(),
        None => String::new(),
    }
}

/// Last segment of a remote path (`"a/b/c.txt"` → `"c.txt"`).
pub fn file_name_of(remote_path: &str) -> String {
    let trimmed = remote_path.trim_end_matches('/');
    trimmed
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(trimmed)
        .to_string()
}

/// A single path segment is safe to send to the server if it is non-empty,
/// not `.`/`..`, and contains no path separators or control characters.
pub fn validate_entry_name(name: &str) -> Result<(), String> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Err("A név nem lehet üres.".to_string());
    }
    if trimmed == "." || trimmed == ".." {
        return Err("A „.” és a „..” nem használható névként.".to_string());
    }
    if trimmed.contains('/') || trimmed.contains('\\') {
        return Err("A név nem tartalmazhat perjelet vagy backslash-t.".to_string());
    }
    if trimmed.chars().any(|c| c.is_control()) {
        return Err("A név nem tartalmazhat vezérlőkaraktereket.".to_string());
    }
    if trimmed.chars().count() > 200 {
        return Err("A név legfeljebb 200 karakter lehet.".to_string());
    }
    Ok(())
}

/// Local temporary path used while a download is in progress:
/// `photo.jpg` → `photo.jpg.part`.
pub fn part_path_for(local_path: &Path) -> PathBuf {
    let mut os = local_path.as_os_str().to_os_string();
    os.push(".part");
    PathBuf::from(os)
}

/// Format a byte count using binary units with a Hungarian decimal comma.
pub fn format_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    let value = bytes as f64;
    if bytes < 1024 {
        format!("{bytes} B")
    } else if value < KIB * KIB {
        format!("{:.1} KiB", value / KIB).replace('.', ",")
    } else if value < KIB * KIB * KIB {
        format!("{:.1} MiB", value / (KIB * KIB)).replace('.', ",")
    } else {
        format!("{:.2} GiB", value / (KIB * KIB * KIB)).replace('.', ",")
    }
}

/// Download progress fraction in `0.0..=1.0`.
pub fn transfer_fraction(done: u64, total: Option<u64>) -> f32 {
    match total {
        Some(total) if total > 0 => (done as f64 / total as f64).clamp(0.0, 1.0) as f32,
        _ => 0.0,
    }
}

/// Format a Unix timestamp (seconds, UTC) as `YYYY-MM-DD HH:MM`.
///
/// Uses the well-known civil-from-days algorithm so the desktop client needs
/// no date/time crate. `0` (unknown) yields a dash.
pub fn format_unix_utc(secs: u64) -> String {
    if secs == 0 {
        return "–".to_string();
    }
    let days = (secs / 86_400) as i64;
    let time_of_day = secs % 86_400;
    let hour = time_of_day / 3_600;
    let minute = (time_of_day % 3_600) / 60;

    // Howard Hinnant's civil_from_days.
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097; // [0, 146096]
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365; // [0, 399]
    let year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let day = doy - (153 * mp + 2) / 5 + 1; // [1, 31]
    let month = if mp < 10 { mp + 3 } else { mp - 9 }; // [1, 12]
    let year = if month <= 2 { year + 1 } else { year };
    format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn endpoint_parse_accepts_common_forms() {
        let e = Endpoint::parse("192.168.1.25:47123").unwrap();
        assert_eq!(e.host, "192.168.1.25");
        assert_eq!(e.port, 47123);
        assert_eq!(e.base_url(), "https://192.168.1.25:47123");
        assert_eq!(e.ws_url(), "wss://192.168.1.25:47123/api/v1/events");
        assert_eq!(e.display(), "192.168.1.25:47123");

        let default_port = Endpoint::parse(" 192.168.1.25 ").unwrap();
        assert_eq!(default_port.port, DEFAULT_PORT);

        let with_scheme = Endpoint::parse("https://phone.local:50000/").unwrap();
        assert_eq!(with_scheme.host, "phone.local");
        assert_eq!(with_scheme.port, 50000);

        let http_scheme = Endpoint::parse("http://192.168.1.25:1234").unwrap();
        assert_eq!(http_scheme.base_url(), "https://192.168.1.25:1234");

        let localhost = Endpoint::parse("localhost").unwrap();
        assert_eq!(localhost.host, "localhost");
        assert_eq!(localhost.port, DEFAULT_PORT);
    }

    #[test]
    fn endpoint_parse_rejects_bad_input() {
        for bad in [
            "",
            "   ",
            "https://",
            "192.168.1.25:0",
            "192.168.1.25:notaport",
            "192.168.1.25:70000",
            ":47123",
            "[::1]:47123",
            "192.168.1.25/extra/path",
            "bad host:47123",
        ] {
            assert!(Endpoint::parse(bad).is_err(), "should reject {bad:?}");
        }
    }

    #[test]
    fn error_translation_covers_server_codes() {
        let invalid = serde_json::to_string(&ErrorResponse {
            error: error_codes::INVALID_CODE.into(),
            message: "Incorrect pairing code.".into(),
            remaining_attempts: Some(3),
            retry_after_secs: None,
        })
        .unwrap();
        let text = translate_error_body(403, &invalid);
        assert!(text.contains("Hibás párosító kód"), "{text}");
        assert!(text.contains('3'), "{text}");

        let locked = serde_json::to_string(&ErrorResponse {
            error: error_codes::CODE_LOCKED.into(),
            message: "Too many failed attempts.".into(),
            remaining_attempts: None,
            retry_after_secs: Some(29),
        })
        .unwrap();
        let text = translate_error_body(429, &locked);
        assert!(text.contains("Túl sok hibás próbálkozás"), "{text}");
        assert!(text.contains("29"), "{text}");

        let no_code = serde_json::to_string(&ErrorResponse::new(
            error_codes::NO_ACTIVE_CODE,
            "No active pairing code.",
        ))
        .unwrap();
        assert!(translate_error_body(403, &no_code).contains("Nincs érvényes párosító kód"));

        let forbidden = serde_json::to_string(&ErrorResponse::new(
            error_codes::PATH_FORBIDDEN,
            "Access outside the shared folder is not allowed.",
        ))
        .unwrap();
        assert!(translate_error_body(403, &forbidden).contains("megtagadva"));

        let conflict = serde_json::to_string(&ErrorResponse::new(
            error_codes::ALREADY_EXISTS,
            "exists",
        ))
        .unwrap();
        assert!(translate_error_body(409, &conflict).contains("Már létezik"));

        // Unknown body → status based fallback.
        assert!(translate_error_body(401, "<html>").contains("munkamenet"));
        assert!(translate_error_body(500, "").contains("500"));
        // All translations are non-empty Hungarian sentences.
        for status in [400u16, 401, 403, 404, 409, 418, 500, 503] {
            assert!(!translate_error_body(status, "not json").is_empty());
        }
    }

    #[test]
    fn disconnect_reasons_are_translated() {
        assert_eq!(
            translate_disconnect_reason(disconnect_reasons::BY_CLIENT, ""),
            "A kapcsolat bontva."
        );
        assert!(translate_disconnect_reason(disconnect_reasons::BY_HOST, "")
            .contains("telefon bontotta"));
        assert!(
            translate_disconnect_reason(disconnect_reasons::SERVER_STOPPED, "")
                .contains("kikapcsolta az elérhetőséget")
        );
        assert!(translate_disconnect_reason(disconnect_reasons::SESSION_REPLACED, "")
            .contains("másik eszköz"));
        assert_eq!(translate_disconnect_reason("connection_lost", "Megszakadt."), "Megszakadt.");
        assert_eq!(translate_disconnect_reason("unknown", "Szerver üzenet"), "Szerver üzenet");
        assert_eq!(translate_disconnect_reason("unknown", "  "), "A kapcsolat megszűnt.");
    }

    #[test]
    fn remote_path_helpers() {
        assert_eq!(join_remote("", "a.txt"), "a.txt");
        assert_eq!(join_remote("docs", "a.txt"), "docs/a.txt");
        assert_eq!(join_remote("docs/2026", "a.txt"), "docs/2026/a.txt");
        assert_eq!(join_remote("/docs/", "/a.txt/"), "docs/a.txt");
        assert_eq!(join_remote("", ""), "");

        assert_eq!(parent_of_remote("a/b/c.txt"), "a/b");
        assert_eq!(parent_of_remote("c.txt"), "");
        assert_eq!(file_name_of("a/b/c.txt"), "c.txt");
        assert_eq!(file_name_of("c.txt"), "c.txt");
        assert_eq!(file_name_of("a/b/"), "b");
        assert_eq!(file_name_of("a\\b\\c.txt"), "c.txt");
    }

    #[test]
    fn entry_name_validation() {
        assert!(validate_entry_name("új mappa").is_ok());
        assert!(validate_entry_name("report-2026_final.pdf").is_ok());
        for bad in ["", "   ", ".", "..", "a/b", "a\\b", "../x", "bad\nname"] {
            assert!(validate_entry_name(bad).is_err(), "should reject {bad:?}");
        }
        assert!(validate_entry_name(&"x".repeat(201)).is_err());
    }

    #[test]
    fn part_path_appends_suffix() {
        let part = part_path_for(Path::new("C:/Users/Test/letöltés.bin"));
        assert_eq!(part, PathBuf::from("C:/Users/Test/letöltés.bin.part"));
        let bare = part_path_for(Path::new("file.txt"));
        assert_eq!(bare, PathBuf::from("file.txt.part"));
    }

    #[test]
    fn byte_formatting_is_human_readable() {
        assert_eq!(format_bytes(0), "0 B");
        assert_eq!(format_bytes(1023), "1023 B");
        assert_eq!(format_bytes(1024), "1,0 KiB");
        assert_eq!(format_bytes(1536), "1,5 KiB");
        assert_eq!(format_bytes(5 * 1024 * 1024), "5,0 MiB");
        assert_eq!(format_bytes(3 * 1024 * 1024 * 1024), "3,00 GiB");
    }

    #[test]
    fn transfer_fraction_is_clamped() {
        assert_eq!(transfer_fraction(50, Some(100)), 0.5);
        assert_eq!(transfer_fraction(150, Some(100)), 1.0);
        assert_eq!(transfer_fraction(0, Some(0)), 0.0);
        assert_eq!(transfer_fraction(10, None), 0.0);
    }

    #[test]
    fn unix_timestamp_formatting() {
        assert_eq!(format_unix_utc(0), "–");
        assert_eq!(format_unix_utc(1), "1970-01-01 00:00");
        assert_eq!(format_unix_utc(86_400), "1970-01-02 00:00");
        // 2026-12-18 12:34 UTC
        assert_eq!(format_unix_utc(1_797_597_240), "2026-12-18 12:34");
        // Leap day
        assert_eq!(format_unix_utc(1_709_164_800), "2024-02-29 00:00");
    }
}
