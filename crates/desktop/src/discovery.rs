//! mDNS / DNS-SD discovery of phones that currently advertise
//! `_mvplink._tcp.local.` on the local network.
//!
//! Discovery runs in its own background thread with a blocking receive loop
//! (polling a stop flag every 200 ms) and reports results to the UI through a
//! standard channel; the UI drains it once per frame with [`Discovery::try_recv`].
//! Manual `IP:port` entry in the UI works even when mDNS is blocked by the
//! network or unavailable on the machine.

use std::net::Ipv4Addr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::thread::JoinHandle;
use std::time::Duration;

use eframe::egui;
use mdns_sd::{RecvTimeoutError, ResolvedService, ServiceDaemon, ServiceEvent};
use mvp_link_core::protocol::SERVICE_TYPE;

/// A phone found via mDNS.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredDevice {
    /// Fully qualified service instance name (unique key, used for removal).
    pub fullname: String,
    /// Human readable device name (TXT `device`, or the instance label).
    pub name: String,
    /// mDNS host name without the trailing dot.
    pub host: String,
    /// Usable IPv4 addresses, loopback last (the phone normally has one LAN
    /// address; hot-spot + Wi-Fi setups may expose several).
    pub addresses: Vec<Ipv4Addr>,
    pub port: u16,
    pub protocol_version: Option<String>,
}

impl DiscoveredDevice {
    /// `ip:port` for the address input (first, non-loopback IPv4 address).
    pub fn display_address(&self) -> String {
        match self.addresses.first() {
            Some(ip) => format!("{ip}:{}", self.port),
            None => format!("{}:{}", self.host, self.port),
        }
    }

    /// All advertised IPv4 addresses as `a, b` for tooltips.
    pub fn addresses_text(&self) -> String {
        self.addresses
            .iter()
            .map(|ip| format!("{ip}:{}", self.port))
            .collect::<Vec<_>>()
            .join(", ")
    }
}

/// Event sent from the discovery thread to the UI.
#[derive(Debug, Clone)]
pub enum DiscoveryEvent {
    /// A service was resolved (or re-resolved with fresh addresses).
    Found(DiscoveredDevice),
    /// A service said goodbye / expired; carries the fullname.
    Removed(String),
    /// mDNS could not be started on this machine.
    Error(String),
}

/// Handle to the background discovery thread. Dropping it stops browsing and
/// waits (at most ~200 ms) for the thread to unregister from mDNS.
pub struct Discovery {
    events: Receiver<DiscoveryEvent>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Discovery {
    /// Start browsing for `_mvplink._tcp.local.` services.
    ///
    /// `repaint` is the egui context of the UI: every reported event wakes the
    /// UI up so discovered phones appear without requiring mouse movement.
    pub fn start(repaint: egui::Context) -> Self {
        let (tx, rx) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = Arc::clone(&stop);
        match std::thread::Builder::new()
            .name("mvp-link-discovery".to_string())
            .spawn(move || discovery_thread(tx, thread_stop, repaint))
        {
            Ok(thread) => Self {
                events: rx,
                stop,
                thread: Some(thread),
            },
            Err(err) => {
                // Report the failure through the same channel the UI polls.
                let (tx, rx) = mpsc::channel();
                let _ = tx.send(DiscoveryEvent::Error(format!(
                    "Az mDNS kereső szál nem indítható: {err}"
                )));
                Self {
                    events: rx,
                    stop,
                    thread: None,
                }
            }
        }
    }

    /// Non-blocking poll for the next discovery event.
    pub fn try_recv(&self) -> Option<DiscoveryEvent> {
        match self.events.try_recv() {
            Ok(event) => Some(event),
            Err(TryRecvError::Empty) | Err(TryRecvError::Disconnected) => None,
        }
    }
}

impl Drop for Discovery {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn discovery_thread(
    tx: mpsc::Sender<DiscoveryEvent>,
    stop: Arc<AtomicBool>,
    repaint: egui::Context,
) {
    let send = |event: DiscoveryEvent| -> bool {
        if tx.send(event).is_ok() {
            repaint.request_repaint();
            true
        } else {
            false
        }
    };

    let daemon = match ServiceDaemon::new() {
        Ok(daemon) => daemon,
        Err(err) => {
            send(DiscoveryEvent::Error(format!(
                "Az mDNS szolgáltatás nem indítható: {err}"
            )));
            return;
        }
    };
    let receiver = match daemon.browse(SERVICE_TYPE) {
        Ok(receiver) => receiver,
        Err(err) => {
            send(DiscoveryEvent::Error(format!(
                "Az mDNS keresés nem indítható: {err}"
            )));
            let _ = daemon.shutdown();
            return;
        }
    };

    while !stop.load(Ordering::SeqCst) {
        match receiver.recv_timeout(Duration::from_millis(200)) {
            Ok(ServiceEvent::ServiceResolved(resolved)) => {
                if let Some(device) = device_from_resolved(&resolved)
                    && !send(DiscoveryEvent::Found(device))
                {
                    break;
                }
            }
            Ok(ServiceEvent::ServiceRemoved(_, fullname)) => {
                if !send(DiscoveryEvent::Removed(fullname)) {
                    break;
                }
            }
            Ok(ServiceEvent::SearchStopped(_)) => break,
            // SearchStarted / ServiceFound are not needed: the important
            // information (addresses, port, TXT) arrives with ServiceResolved.
            Ok(_) => {}
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }

    let _ = daemon.stop_browse(SERVICE_TYPE);
    let _ = daemon.shutdown();
}

/// Build a [`DiscoveredDevice`] from an mDNS resolution result. Returns
/// `None` when there is no usable IPv4 address or port.
fn device_from_resolved(resolved: &ResolvedService) -> Option<DiscoveredDevice> {
    let port = resolved.get_port();
    if port == 0 {
        return None;
    }
    let mut addresses: Vec<Ipv4Addr> = resolved.get_addresses_v4().into_iter().collect();
    // Prefer routable LAN addresses over loopback / link-local ones.
    addresses.sort_by_key(|ip| (ip.is_loopback(), ip.is_link_local(), ip.octets()));
    if addresses.is_empty() {
        return None;
    }

    let fullname = resolved.get_fullname().to_string();
    let name = resolved
        .get_property_val_str("device")
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| instance_label(&fullname));
    let protocol_version = resolved.get_property_val_str("proto").map(str::to_string);
    let host = resolved.get_hostname().trim_end_matches('.').to_string();

    Some(DiscoveredDevice {
        fullname,
        name,
        host,
        addresses,
        port,
        protocol_version,
    })
}

/// Extract the human readable instance label from a DNS-SD fullname like
/// `MVP-PC Phone-1a2b3c4d._mvplink._tcp.local.` → `MVP-PC Phone-1a2b3c4d`.
fn instance_label(fullname: &str) -> String {
    let head = fullname.split("._").next().unwrap_or(fullname);
    let head = head.trim_end_matches('.');
    if head.is_empty() {
        "MVP-Link telefon".to_string()
    } else {
        head.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn instance_label_strips_service_suffix() {
        assert_eq!(
            instance_label("MVP-PC Phone-1a2b3c4d._mvplink._tcp.local."),
            "MVP-PC Phone-1a2b3c4d"
        );
        assert_eq!(instance_label("Phone._mvplink._tcp.local."), "Phone");
        assert_eq!(instance_label("PlainName"), "PlainName");
        assert_eq!(instance_label(""), "MVP-Link telefon");
    }

    #[test]
    fn display_address_uses_first_ipv4_and_port() {
        let device = DiscoveredDevice {
            fullname: "Phone._mvplink._tcp.local.".into(),
            name: "Phone".into(),
            host: "mvplink-1234.local".into(),
            addresses: vec![Ipv4Addr::new(192, 168, 1, 25), Ipv4Addr::new(10, 0, 0, 2)],
            port: 47123,
            protocol_version: Some("1.0".into()),
        };
        assert_eq!(device.display_address(), "192.168.1.25:47123");
        assert_eq!(
            device.addresses_text(),
            "192.168.1.25:47123, 10.0.0.2:47123"
        );
    }
}
