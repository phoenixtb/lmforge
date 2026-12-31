//! Finds engines that announce themselves on the network (ADR-017).
//!
//! Anyone on the network can announce anything. What is found only fills in the
//! form; the user compares the certificate before the app sends a key.

use std::collections::BTreeMap;
use std::net::IpAddr;
use std::time::Duration;

use mdns_sd::{ServiceDaemon, ServiceEvent, instance_name_unescaped};
use serde::Serialize;

/// The daemon announces the same type (`src/server/discovery.rs`).
const SERVICE: &str = "_lmforge._tcp.local.";
const SEARCH: Duration = Duration::from_secs(3);

#[derive(Debug, PartialEq, Serialize)]
pub struct Found {
    name: String,
    address: String,
}

/// Look for engines on the network, for a few seconds.
#[tauri::command]
pub async fn find_engines() -> Result<Vec<Found>, String> {
    let daemon = ServiceDaemon::new().map_err(|e| e.to_string())?;
    let found = search(&daemon).await.map_err(|e| e.to_string());
    let _ = daemon.shutdown();
    found
}

async fn search(daemon: &ServiceDaemon) -> mdns_sd::Result<Vec<Found>> {
    let events = daemon.browse(SERVICE)?;
    // By name: an engine is reported again when more of its addresses are known.
    let mut found = BTreeMap::new();
    let collect = async {
        while let Ok(event) = events.recv_async().await {
            let ServiceEvent::ServiceResolved(engine) = event else {
                continue;
            };
            let addresses = engine.addresses.iter().map(|address| address.to_ip_addr());
            if let Some(address) = address(addresses, engine.port) {
                found.insert(instance_name_unescaped(&engine.fullname), address);
            }
        }
    };
    let _ = tokio::time::timeout(SEARCH, collect).await;
    let engines = found.into_iter();
    Ok(engines
        .map(|(name, address)| Found { name, address })
        .collect())
}

/// Where to reach the engine: IPv4 if there is one, as people know these addresses.
/// Addresses that need the name of a network interface do not work in a URL.
fn address(addresses: impl Iterator<Item = IpAddr>, port: u16) -> Option<String> {
    let usable = |ip: &IpAddr| match ip {
        IpAddr::V4(ip) => !ip.is_loopback() && !ip.is_link_local(),
        IpAddr::V6(ip) => !ip.is_loopback() && !ip.is_unicast_link_local(),
    };
    let best = addresses.filter(usable).min()?;
    Some(format!("https://{}", std::net::SocketAddr::new(best, port)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_address_is_one_that_works_in_a_url() {
        let of =
            |addresses: &[&str]| address(addresses.iter().map(|ip| ip.parse().unwrap()), 11443);
        let both = of(&["fd00::2", "169.254.1.1", "192.168.1.20", "127.0.0.1"]);
        assert_eq!(both.as_deref(), Some("https://192.168.1.20:11443"));
        assert_eq!(
            of(&["fe80::1", "fd00::2"]).as_deref(),
            Some("https://[fd00::2]:11443")
        );
        assert_eq!(of(&["fe80::1"]), None);
    }
}
