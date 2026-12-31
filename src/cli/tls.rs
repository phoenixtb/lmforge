use anyhow::Result;

use crate::config::LmForgeConfig;
use crate::server::tls::{Certificate, addresses};

/// `lmforge tls` — what another machine needs to connect with https
pub fn run(config: &LmForgeConfig, renew: bool) -> Result<()> {
    if renew {
        anyhow::ensure!(
            config.tls.cert_file.is_none(),
            "The certificate is your own ([tls] cert_file in config.toml). Replace the file, then restart the daemon."
        );
        Certificate::of(config)?.create()?;
        println!("✓ New certificate. Restart the daemon to use it: lmforge service restart\n");
    }
    if !config.tls.enabled {
        println!("https is off. To turn it on, put this in config.toml and restart the daemon:");
        println!("\n  [tls]\n  enabled = true");
        return Ok(());
    }

    let certificate = Certificate::ensure(config)?;
    println!("Addresses:");
    for address in addresses(&config.tls.bind_address, config.tls.port) {
        println!("  {address}");
    }
    println!("Certificate:");
    println!("  {}", certificate.cert_file.display());
    println!("SHA-256 fingerprint, to compare with the one the desktop app shows:");
    println!("  {}", certificate.fingerprint()?);
    Ok(())
}
