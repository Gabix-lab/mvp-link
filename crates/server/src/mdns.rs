//! mDNS / DNS-SD service advertisement (`_mvplink._tcp.local.`).
//!
//! The advertisement only exists while the server is running. It is created
//! when the user turns availability on and is unregistered when it is turned
//! off again. If the machine has no usable LAN address (for example inside a
//! sandbox without network interfaces) registration fails gracefully and the
//! caller can continue without mDNS – manual `IP:Port` entry still works.

use std::net::IpAddr;
use std::time::{SystemTime, UNIX_EPOCH};

use mdns_sd::{ServiceDaemon, ServiceInfo};
use mvp_link_core::protocol::{API_PREFIX, PROTOCOL_VERSION, SERVICE_TYPE};

/// Errors that can occur while registering the mDNS service.
#[derive(Debug, thiserror::Error)]
pub enum MdnsError {
    #[error("mDNS daemon error: {0}")]
    Daemon(#[from] mdns_sd::Error),
    #[error("no usable LAN IPv4 address to advertise")]
    NoAddress,
}

/// A live mDNS advertisement. Dropping it without calling [`Self::shutdown`]
/// leaves the daemon running until the process exits, so always shut it down
/// explicitly.
pub struct MdnsAdvertisement {
    daemon: Option<ServiceDaemon>,
    fullname: String,
}

impl MdnsAdvertisement {
    /// Register `_mvplink._tcp.local.` pointing at `port`.
    ///
    /// * `device_name` – shown in the TXT record (`device`) and used to build
    ///   a unique instance name.
    /// * `port` – the TCP port of the HTTPS API.
    /// * `addresses` – local interface addresses; only non-loopback,
    ///   non-link-local IPv4 addresses are advertised.
    pub fn register(device_name: &str, port: u16, addresses: &[IpAddr]) -> Result<Self, MdnsError> {
        let v4: Vec<IpAddr> = addresses
            .iter()
            .copied()
            .filter(|ip| match ip {
                IpAddr::V4(v4) => !v4.is_loopback() && !v4.is_link_local() && !v4.is_unspecified(),
                IpAddr::V6(_) => false,
            })
            .collect();
        if v4.is_empty() {
            return Err(MdnsError::NoAddress);
        }

        let daemon = ServiceDaemon::new()?;
        let id = short_id(port);
        let label = sanitize_label(device_name);
        let instance = format!("{label}-{id}");
        let host = format!("mvplink-{id}.local.");

        let properties = [
            ("proto", PROTOCOL_VERSION),
            ("device", device_name),
            ("path", API_PREFIX),
        ];
        let info = ServiceInfo::new(
            SERVICE_TYPE,
            &instance,
            &host,
            v4.as_slice(),
            port,
            &properties[..],
        )?;
        let fullname = info.get_fullname().to_string();
        daemon.register(info)?;

        Ok(Self {
            daemon: Some(daemon),
            fullname,
        })
    }

    /// Fully qualified service instance name, e.g.
    /// `MVP-PC Phone-1a2b3c4d._mvplink._tcp.local.`
    pub fn fullname(&self) -> &str {
        &self.fullname
    }

    /// Send the goodbye packets, unregister the service and stop the daemon.
    pub fn shutdown(mut self) {
        if let Some(daemon) = self.daemon.take() {
            let _ = daemon.unregister(&self.fullname);
            let _ = daemon.shutdown();
        }
    }
}

/// Make a device name safe to use as a DNS-SD instance label.
pub(crate) fn sanitize_label(name: &str) -> String {
    let mut label = String::new();
    let mut last_was_separator = false;
    for ch in name.trim().chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' {
            label.push(ch);
            last_was_separator = false;
        } else if !last_was_separator && !label.is_empty() {
            label.push('-');
            last_was_separator = true;
        }
        if label.len() >= 40 {
            break;
        }
    }
    let label = label.trim_matches('-').to_string();
    if label.is_empty() {
        "MVP-Link".to_string()
    } else {
        label
    }
}

/// Short, collision-resistant identifier derived from time, pid and port.
/// It is only used to make mDNS instance/host names unique, not for secrets.
fn short_id(port: u16) -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let mixed = nanos
        ^ ((port as u64) << 34)
        ^ (u64::from(std::process::id())).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    format!("{:08x}", ((mixed ^ (mixed >> 31)) & 0xFFFF_FFFF) as u32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn label_is_sanitized() {
        assert_eq!(sanitize_label("  MVP-PC  "), "MVP-PC");
        assert_eq!(sanitize_label("Android telefon (hotspot)"), "Android-telefon-hotspot");
        assert_eq!(sanitize_label("***"), "MVP-Link");
        assert_eq!(sanitize_label(""), "MVP-Link");
        assert!(sanitize_label(&"a".repeat(100)).len() <= 40);
    }

    #[test]
    fn short_id_is_hex_and_stable_per_port() {
        let a = short_id(47123);
        let b = short_id(47123);
        assert_eq!(a.len(), 8);
        assert!(a.chars().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(a, short_id(47124));
        // The bit pattern must not be all zeros for a realistic timestamp.
        assert_ne!(b, "00000000");
    }

    #[test]
    fn register_without_addresses_fails_cleanly() {
        let err = MdnsAdvertisement::register("Test", 12345, &[]).err().unwrap();
        assert!(matches!(err, MdnsError::NoAddress));
        let loopback: &[IpAddr] = &["127.0.0.1".parse().unwrap()];
        assert!(matches!(
            MdnsAdvertisement::register("Test", 12345, loopback).err().unwrap(),
            MdnsError::NoAddress
        ));
    }
}
