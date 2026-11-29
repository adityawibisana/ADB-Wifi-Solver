use adbqr_proto::auth::AccessKey;
use adbqr_relay::{watch_config, Config, KeyStore, Relay};
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;
use tracing::{error, info, warn};

const USAGE: &str = "\
adbqr-relay: WebSocket relay for adbqr remote debugging

Usage:
  adbqr-relay [--config <file>]   Run the relay (default config: ./relay.toml, if present)
  adbqr-relay gen-key             Print a new random access key

Environment:
  ADBQR_RELAY_LISTEN   Listen address, overrides `listen` (default 0.0.0.0:8080)
  ADBQR_RELAY_KEYS     Comma-separated access keys, added to `keys`
  ADBQR_RELAY_UDP      UDP address helper for direct connections, overrides `udp`
                       (default: the listen address; off turns it off)

Keys in the config file are reloaded when the file changes, so keys can be rotated without a restart.";

/// How often the config file is checked for key changes.
const RELOAD_INTERVAL: Duration = Duration::from_secs(5);

#[tokio::main]
async fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let config_path = match args.iter().map(String::as_str).collect::<Vec<_>>().as_slice() {
        [] => None,
        ["gen-key"] => {
            println!("{}", AccessKey::generate().expose());
            return ExitCode::SUCCESS;
        }
        ["--config" | "-c", path] => Some(PathBuf::from(path)),
        ["--help" | "-h" | "help"] => {
            println!("{USAGE}");
            return ExitCode::SUCCESS;
        }
        _ => {
            eprintln!("{USAGE}");
            return ExitCode::from(2);
        }
    };

    tracing_subscriber::fmt().with_target(false).init();
    let (config, path) = match Config::load(config_path.as_deref()) {
        Ok(loaded) => loaded,
        Err(e) => {
            error!("{e}");
            return ExitCode::FAILURE;
        }
    };
    let keys = KeyStore::new(config.keys);
    if let Some(path) = path {
        info!("config: {}", path.display());
        tokio::spawn(watch_config(path, keys.clone(), RELOAD_INTERVAL));
    }
    let listener = match tokio::net::TcpListener::bind(config.listen).await {
        Ok(listener) => listener,
        Err(e) => {
            error!("can't listen on {}: {e}", config.listen);
            return ExitCode::FAILURE;
        }
    };
    info!("listening on {} with {} key(s)", config.listen, keys.get().len());
    let mut relay = Relay::new(keys);
    if let Some(udp) = config.udp {
        match tokio::net::UdpSocket::bind(udp).await {
            Ok(socket) => {
                info!("direct-connection helper on udp {udp}");
                relay.udp_port = Some(udp.port());
                tokio::spawn(adbqr_relay::udp_helper(socket));
            }
            Err(e) => warn!("no direct-connection helper: can't listen on udp {udp}: {e}"),
        }
    }
    if let Err(e) = adbqr_relay::serve(listener, relay, shutdown()).await {
        error!("{e}");
        return ExitCode::FAILURE;
    }
    info!("stopped");
    ExitCode::SUCCESS
}

/// Resolves on Ctrl+C, or on SIGTERM (what `docker stop` sends).
async fn shutdown() {
    #[cfg(unix)]
    {
        let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).expect("SIGTERM handler");
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = term.recv() => {}
        }
    }
    #[cfg(not(unix))]
    let _ = tokio::signal::ctrl_c().await;
}
