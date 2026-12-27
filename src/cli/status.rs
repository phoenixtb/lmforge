use std::time::Duration;

use anyhow::Result;
use tracing::info;

use crate::cli::daemon_client::{DaemonClient, refusal};
use crate::config::LmForgeConfig;

/// `lmforge status` — Show engine and model status
pub async fn run(config: &LmForgeConfig) -> Result<()> {
    info!("Checking LMForge status...");

    let port = config.port;
    // Short timeout: do not hang if it is not running.
    let daemon = DaemonClient::new(config, Some(Duration::from_secs(2)))?;
    match daemon.get("/lf/status").send().await {
        Ok(response) if response.status().is_success() => {
            let body: serde_json::Value = response.json().await?;
            println!("{}", serde_json::to_string_pretty(&body)?);
        }
        Ok(response) => {
            println!("LMForge is running on port {port}, but does not give its status:");
            println!("  {}", refusal(response).await);
        }
        Err(e) if e.is_timeout() && !e.is_connect() => {
            println!("Something listens on port {port}, but did not answer in time.");
            println!("See what it does with: lmforge logs");
        }
        Err(_) => {
            println!("LMForge is not running on port {port}");
            println!("Start it with: lmforge start");
        }
    }

    Ok(())
}
