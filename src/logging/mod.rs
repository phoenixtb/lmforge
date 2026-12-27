pub mod rotation;

use anyhow::Result;
use tracing_subscriber::{EnvFilter, fmt, layer::SubscriberExt, util::SubscriberInitExt};

use crate::cli::Cli;
use crate::config::LmForgeConfig;

/// What to log: the `--log-level` flag, else `RUST_LOG`, else `log_level` in the
/// config file.
fn filter_directives(flag: Option<&str>, env: Option<String>, configured: &str) -> String {
    flag.map(str::to_string)
        .or_else(|| env.filter(|value| !value.trim().is_empty()))
        .unwrap_or_else(|| configured.to_string())
}

/// Initialize the tracing/logging system with two layers:
/// 1. Human-readable output to stderr (for CLI)
/// 2. JSON structured output to `<data_dir>/logs/lmforge.log.<date>`, where
///    `lmforge logs` and the log API read it
pub fn init(cli: &Cli, config: &LmForgeConfig) -> Result<()> {
    let directives = filter_directives(
        cli.log_level.as_deref(),
        std::env::var("RUST_LOG").ok(),
        &config.log_level,
    );
    let env_filter = EnvFilter::try_new(directives).unwrap_or_else(|_| EnvFilter::new("info"));

    let logs_dir = config.data_dir().join("logs");
    if std::fs::create_dir_all(&logs_dir).is_ok() {
        let file_appender = rotation::create_appender(&logs_dir);
        let (non_blocking, _guard) = tracing_appender::non_blocking(file_appender);

        // Leak the guard so it lives for the process lifetime.
        // This is intentional — the guard must not be dropped or logs are lost.
        std::mem::forget(_guard);

        tracing_subscriber::registry()
            .with(env_filter)
            .with(
                fmt::layer()
                    .with_target(false)
                    .with_ansi(true)
                    .with_writer(std::io::stderr),
            )
            .with(fmt::layer().json().with_writer(non_blocking))
            .init();

        return Ok(());
    }

    // Fallback: stderr only (no file logging)
    tracing_subscriber::registry()
        .with(env_filter)
        .with(
            fmt::layer()
                .with_target(false)
                .with_ansi(true)
                .with_writer(std::io::stderr),
        )
        .init();

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_flag_wins_over_the_environment_and_that_over_the_config_file() {
        let env = || Some("lmforge=trace".to_string());
        assert_eq!(filter_directives(Some("warn"), env(), "debug"), "warn");
        assert_eq!(filter_directives(None, env(), "debug"), "lmforge=trace");
        assert_eq!(filter_directives(None, None, "debug"), "debug");
        assert_eq!(filter_directives(None, Some(" ".into()), "debug"), "debug");
    }
}
