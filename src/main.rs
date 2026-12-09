use clap::{Parser, Subcommand};
use nt_bridge::config::{self, Config};
use nt_bridge::discovery::{self, Found};
use nt_bridge::model::NtInfo;
use nt_bridge::platform::{self, PortGuard, UsbNt};
use nt_bridge::registry::{NtEntry, Registry};
use nt_bridge::server::{self, ServeConfig};
use nt_bridge::session::{Session, SessionConfig};
use nt_bridge::tracker::{self, TrackerConfig};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

/// Keeps the USB MIDI connection to disting NTs and makes them usable from
/// elsewhere.
#[derive(Parser)]
#[command(name = "nt-bridge", version)]
struct Cli {
    /// Use only the MIDI port whose name contains this text. Works for any
    /// MIDI port, e.g. an NT behind a MIDI interface.
    #[arg(long, global = true)]
    port: Option<String>,
    /// Use only the NT with this name (e.g. nt-0077) or serial number.
    #[arg(long, global = true)]
    nt: Option<String>,
    /// Address the NT at this SysEx ID instead of scanning for it.
    #[arg(long, global = true, value_parser = clap::value_parser!(u8).range(0..=126))]
    sysex_id: Option<u8>,
    /// Configuration file. Default: ~/.config/nt-bridge/config.toml, if it exists.
    #[arg(long, global = true)]
    config: Option<PathBuf>,
    /// Try every SysEx ID on each port, to find several NTs on one port.
    #[arg(long, global = true)]
    scan_all_ids: bool,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Serve the NTs over MCP (/mcp) and HTTP (/nts), in the foreground.
    Serve {
        /// Address to listen on. Default 127.0.0.1:3848.
        #[arg(long)]
        listen: Option<SocketAddr>,
        /// File holding the bearer token. Also NT_BRIDGE_TOKEN. Required
        /// for any address other than loopback.
        #[arg(long)]
        token_file: Option<PathBuf>,
    },
    /// List the NTs connected to this machine.
    List,
    /// Print the Bridge's version.
    Version,
}

fn ports(cli: &Cli, cfg: &Config) -> anyhow::Result<Vec<UsbNt>> {
    let mut nts = platform::list();
    if let Some(p) = &cli.port {
        nts.retain(|n| n.port_name.contains(p.as_str()));
        if nts.is_empty() {
            // Not a recognised NT port: any MIDI port by name, without a serial.
            nts = platform::by_port_name(p)?;
        }
    }
    if let Some(want) = &cli.nt {
        nts.retain(|n| {
            base_name(n, cfg) == *want || n.default_name() == *want || n.identity() == *want
        });
    }
    Ok(nts)
}

/// The NT's name before any `-<SysEx ID>` suffix: from config, else
/// `nt-<last 4 of serial>`.
fn base_name(nt: &UsbNt, cfg: &Config) -> String {
    cfg.nt(&nt.identity())
        .and_then(|c| c.name.clone())
        .unwrap_or_else(|| nt.default_name())
}

/// Open an NT's port and find the NTs answering on it.
async fn connect(
    cli: &Cli,
    cfg: &Config,
    nt: &UsbNt,
) -> anyhow::Result<(Session, PortGuard, Vec<Found>)> {
    let preferred = cli
        .sysex_id
        .or_else(|| cfg.nt(&nt.identity()).and_then(|c| c.sysex_id));
    let (session, guard) = platform::open(nt, preferred.unwrap_or(0), SessionConfig::default())?;
    let found = match cli.sysex_id {
        Some(id) => discovery::probe(&session, id, Some(SessionConfig::default().reply_timeout))
            .await
            .into_iter()
            .collect(),
        None => {
            let all = cli.scan_all_ids || cfg.scan_all_ids.unwrap_or(false);
            discovery::discover(&session, preferred, all).await
        }
    };
    Ok((session, guard, found))
}

fn supported(f: &Found) -> bool {
    f.firmware.as_ref().is_some_and(|fw| fw.supported())
}

async fn list(cli: &Cli, cfg: &Config) -> anyhow::Result<()> {
    let nts = ports(cli, cfg)?;
    if nts.is_empty() {
        println!("No disting NT found.");
        return Ok(());
    }
    println!(
        "{:<12} {:<14} {:<10} {:<16} {:>7}  {:<14} STATUS",
        "NAME", "SERIAL", "DEVICE ID", "PORT", "SYSEX", "FIRMWARE"
    );
    for nt in nts {
        let (_session, _guard, found) = connect(cli, cfg, &nt).await?;
        let several = found.len() > 1;
        let rows: Vec<Option<&Found>> = if found.is_empty() {
            vec![None]
        } else {
            found.iter().map(Some).collect()
        };
        for f in rows {
            let name = match f {
                Some(f) if several => format!("{}-{}", base_name(&nt, cfg), f.sysex_id),
                _ => base_name(&nt, cfg),
            };
            println!(
                "{:<12} {:<14} {:<10} {:<16} {:>7}  {:<14} {}",
                name,
                nt.serial.as_deref().unwrap_or("-"),
                format!("{:08x}", nt.device_unique_id),
                nt.port_name,
                f.map_or("-".to_string(), |f| f.sysex_id.to_string()),
                f.map_or("-", |f| f.version.as_str()),
                match f {
                    None => "no reply",
                    Some(f) if supported(f) => "supported",
                    Some(_) => "unsupported",
                },
            );
        }
    }
    Ok(())
}

async fn serve(
    cli: &Cli,
    cfg: &Config,
    listen: Option<SocketAddr>,
    token_file: Option<PathBuf>,
) -> anyhow::Result<()> {
    let token = config::token(
        token_file.as_deref(),
        std::env::var("NT_BRIDGE_TOKEN").ok(),
        cfg,
    )?;
    let max_file = cfg.max_file_mib.unwrap_or(8) as usize * (1 << 20);
    let serve_cfg = ServeConfig {
        listen: listen
            .or(cfg.listen)
            .unwrap_or_else(|| server::DEFAULT_LISTEN.parse().expect("valid default")),
        token,
        max_body: server::body_limit(max_file),
        max_file,
    };
    server::check(&serve_cfg)?;
    let tracker_cfg = TrackerConfig {
        sweep_interval: Duration::from_millis(cfg.sweep_interval_ms.unwrap_or(1000)),
        ..TrackerConfig::default()
    };

    let mut entries = Vec::new();
    let mut guards = Vec::new();
    for nt in ports(cli, cfg)? {
        // One NT that cannot be opened must not stop the others.
        let (session, guard, found) = match connect(cli, cfg, &nt).await {
            Ok(c) => c,
            Err(e) => {
                warn!(port = %nt.port_name, identity = %nt.identity(), error = %e, "cannot open NT; skipped");
                continue;
            }
        };
        let Some(f) = found.first() else {
            warn!(port = %nt.port_name, identity = %nt.identity(), "NT did not answer; skipped");
            continue;
        };
        if found.len() > 1 {
            // One session per port addresses one SysEx ID at a time.
            warn!(
                port = %nt.port_name,
                ids = ?found.iter().map(|f| f.sysex_id).collect::<Vec<_>>(),
                "several NTs on one port; serving only SysEx ID {}", f.sysex_id
            );
        }
        if let Err(e) = session.set_sysex_id(f.sysex_id).await {
            warn!(port = %nt.port_name, error = %e, "NT went away while starting; skipped");
            continue;
        }
        let mut name = base_name(&nt, cfg);
        if entries.iter().any(|e: &NtEntry| e.name == name) {
            // Two serials ending in the same four characters.
            let unique = format!("{name}-{}", nt.identity());
            warn!(%name, %unique, "NT name already taken; using the serial");
            name = unique;
        }
        let model = supported(f).then(|| {
            let info = NtInfo {
                name: name.clone(),
                identity: nt.identity(),
                sysex_id: f.sysex_id,
                firmware: f.version.clone(),
                io: None,
            };
            tracker::spawn(session.clone(), info, tracker_cfg.clone())
        });
        if model.is_none() {
            warn!(%name, firmware = %f.version, "firmware older than 1.21: listed as unsupported");
        }
        info!(%name, identity = %nt.identity(), sysex_id = f.sysex_id, firmware = %f.version, "serving NT");
        entries.push(NtEntry {
            name,
            identity: nt.identity(),
            port: nt.port_name.clone(),
            firmware: f.version.clone(),
            session,
            model,
        });
        guards.push(guard);
    }
    if entries.is_empty() {
        warn!("no NT found; serving an empty list");
    }
    let registry = Arc::new(Registry::new(entries));
    let cancel = CancellationToken::new();
    let stop = cancel.clone();
    tokio::spawn(async move {
        shutdown_signal().await;
        info!("stopping");
        stop.cancel();
    });
    let result = server::serve(registry, serve_cfg, cancel).await;
    drop(guards);
    result
}

/// Ctrl-C, or SIGTERM (e.g. from launchd or `kill`).
async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        match signal(SignalKind::terminate()) {
            Ok(mut term) => {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {}
                    _ = term.recv() => {}
                }
            }
            Err(_) => {
                let _ = tokio::signal::ctrl_c().await;
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    let default_level = match cli.command {
        Command::Serve { .. } => "info",
        _ => "warn",
    };
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| default_level.into()),
        )
        .init();
    let cfg = Config::load(cli.config.as_deref())?;
    match &cli.command {
        Command::Serve { listen, token_file } => {
            serve(&cli, &cfg, *listen, token_file.clone()).await
        }
        Command::List => list(&cli, &cfg).await,
        Command::Version => {
            println!("nt-bridge {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
    }
}
