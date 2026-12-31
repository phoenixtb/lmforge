//! Lets the desktop app find this engine on the network (ADR-017).

use mdns_sd::{ServiceDaemon, ServiceInfo};
use tracing::{info, warn};

use crate::config::TlsConfig;

/// The app looks for the same type (`ui/src-tauri/src/discovery.rs`).
const SERVICE: &str = "_lmforge._tcp.local.";

/// Answer searches for LMForge engines with the https address, as long as the
/// returned value lives. A failure is logged: everything else works without.
pub fn announce(tls: &TlsConfig) -> Option<ServiceDaemon> {
    let machine = sysinfo::System::host_name().unwrap_or_else(|| "lmforge".to_string());
    let machine = machine.split('.').next().unwrap_or(&machine);
    let announced = service(machine, tls).and_then(|service| {
        let daemon = ServiceDaemon::new()?;
        daemon.register(service)?;
        Ok(daemon)
    });
    match announced {
        Ok(daemon) => {
            info!(name = machine, port = tls.port, "Announced on the network");
            Some(daemon)
        }
        Err(error) => {
            warn!(%error, "Cannot announce this engine on the network; add it by its address");
            None
        }
    }
}

fn service(machine: &str, tls: &TlsConfig) -> mdns_sd::Result<ServiceInfo> {
    // Not `<machine>.local`, which belongs to the operating system's own announcement.
    let host = format!("lmforge-{}.local.", machine.to_lowercase());
    let version = [("version", env!("CARGO_PKG_VERSION"))];
    let address = tls.bind_address.trim_matches(['[', ']']);
    match address.parse::<std::net::IpAddr>() {
        Ok(ip) if !ip.is_unspecified() => {
            ServiceInfo::new(SERVICE, machine, &host, ip, tls.port, &version[..])
        }
        _ => ServiceInfo::new(SERVICE, machine, &host, "", tls.port, &version[..])
            .map(ServiceInfo::enable_addr_auto),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn announces_the_https_port_and_only_an_address_it_listens_on() {
        let mut tls = TlsConfig::default();
        let everywhere = service("GPU-box", &tls).unwrap();
        assert_eq!(everywhere.get_fullname(), "GPU-box._lmforge._tcp.local.");
        assert_eq!(everywhere.get_hostname(), "lmforge-gpu-box.local.");
        assert_eq!(everywhere.get_port(), 11443);
        assert!(everywhere.is_addr_auto());

        tls.bind_address = "192.168.1.20".to_string();
        let one = service("GPU-box", &tls).unwrap();
        assert!(!one.is_addr_auto());
        assert_eq!(one.get_addresses().len(), 1);
    }
}
