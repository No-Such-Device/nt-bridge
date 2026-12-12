#[cfg(target_os = "macos")]
mod menu_bar;

use clap::{Parser, Subcommand};
use nt_bridge::config::{self, Config};
use nt_bridge::discovery::Found;
use nt_bridge::hotplug::{self, Hotplug, PlatformPorts, PortFilter};
use nt_bridge::platform;
use nt_bridge::registry::Registry;
use nt_bridge::server::{self, ServeConfig};
use nt_bridge::session::SessionConfig;
use nt_bridge::tracker::TrackerConfig;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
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

impl Cli {
    fn filter(&self) -> PortFilter {
        PortFilter {
            port: self.port.clone(),
            nt: self.nt.clone(),
            sysex_id: self.sysex_id,
            scan_all_ids: self.scan_all_ids,
        }
    }
}

#[derive(Subcommand)]
enum Command {
    /// Serve the NTs over MCP (/mcp), REST (/nts), and WebSocket (/nts/{name}/midi), in the foreground.
    Serve {
        /// Address to listen on. Default 127.0.0.1:3848.
        #[arg(long)]
        listen: Option<SocketAddr>,
        /// File holding the bearer token. Also NT_BRIDGE_TOKEN. Required
        /// for any address other than loopback.
        #[arg(long)]
        token_file: Option<PathBuf>,
        /// Private pipe protocol for the bundled macOS app.
        #[cfg(target_os = "macos")]
        #[arg(long, hide = true)]
        menu_bar: bool,
    },
    /// List the NTs connected to this machine.
    List,
    /// Emit the REST API's OpenAPI 3.1.0 specification from the code.
    Openapi {
        /// Emit JSON instead of YAML.
        #[arg(long)]
        json: bool,
    },
    /// Emit or install the built-in disting NT operator Agent Skill.
    Skill {
        /// Print one reference topic instead of SKILL.md (signal-flow, mappings, presets, polysynths, sd-card, controls).
        #[arg(long, conflicts_with = "install")]
        topic: Option<String>,
        /// Write SKILL.md and references/*.md into this directory (e.g. ~/.agents/skills/disting-nt-operator).
        #[arg(long)]
        install: Option<PathBuf>,
    },
    /// Print the Bridge's version.
    Version,
}

async fn list(cli: &Cli, cfg: &Config) -> anyhow::Result<()> {
    let filter = cli.filter();
    let nts = hotplug::filtered_ports(&PlatformPorts, &filter, cfg)?;
    if nts.is_empty() {
        println!("No disting NT found.");
        return Ok(());
    }
    println!(
        "{:<12} {:<14} {:<10} {:<16} {:>7}  {:<14} STATUS",
        "NAME", "SERIAL", "DEVICE ID", "PORT", "SYSEX", "FIRMWARE"
    );
    for nt in nts {
        let (_session, found) =
            hotplug::connect(&PlatformPorts, &filter, cfg, &nt, SessionConfig::default()).await?;
        let several = found.len() > 1;
        let rows: Vec<Option<&Found>> = if found.is_empty() {
            vec![None]
        } else {
            found.iter().map(Some).collect()
        };
        for f in rows {
            let name = match f {
                Some(f) if several => format!("{}-{}", hotplug::base_name(&nt, cfg), f.sysex_id),
                _ => hotplug::base_name(&nt, cfg),
            };
            println!(
                "{:<12} {:<14} {:<10} {:<16} {:>7}  {:<14} {}",
                name,
                nt.serial.as_deref().unwrap_or("-"),
                // 0 where there is none (Linux, or a port found by name).
                match nt.device_unique_id {
                    0 => "-".to_string(),
                    id => format!("{id:08x}"),
                },
                nt.port_name,
                f.map_or("-".to_string(), |f| f.sysex_id.to_string()),
                f.map_or("-", |f| f.version.as_str()),
                match f {
                    None => "no reply",
                    Some(f) if f.supported() => "supported",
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
    let listen_addr = listen
        .or(cfg.listen)
        .unwrap_or_else(|| server::DEFAULT_LISTEN.parse().expect("valid default"));
    let server = ServeConfig::new(listen_addr, token, cfg.max_file_bytes())?
        .bind()
        .await?;
    let cancel = CancellationToken::new();
    #[cfg(target_os = "macos")]
    if matches!(cli.command, Command::Serve { menu_bar: true, .. }) {
        menu_bar::watch_parent(cancel.clone());
    }

    // Before any port is opened: CoreMIDI updates this process's port list
    // only once a run loop serves its notifications.
    let setup_changes = platform::watch();
    let registry = Arc::new(Registry::default());
    let mut hp = Hotplug::new(
        PlatformPorts,
        cli.filter(),
        cfg.clone(),
        registry.clone(),
        TrackerConfig::default(),
    );
    tokio::select! {
        result = hp.sync_initial() => result?,
        () = cancel.cancelled() => return Ok(()),
    }
    if registry.all().is_empty() {
        warn!("no NT found; serving an empty list");
    }
    #[cfg(target_os = "macos")]
    if matches!(cli.command, Command::Serve { menu_bar: true, .. }) {
        tokio::spawn(menu_bar::report(server.local_addr()?, registry.clone()));
    }
    let stop = cancel.clone();
    tokio::spawn(async move {
        shutdown_signal().await;
        info!("stopping");
        stop.cancel();
    });
    let watching = async {
        match setup_changes {
            Some(changes) => {
                hp.run(changes).await;
                warn!(
                    "the MIDI setup watcher stopped: NTs plugged in or out are no longer followed"
                );
            }
            None => warn!("no MIDI setup watcher: NTs are found at start only"),
        }
        // The server runs on regardless; each session owns its MIDI port.
        std::future::pending::<()>().await
    };
    tokio::select! {
        result = server.serve(registry, cancel) => result,
        () = watching => Ok(()),
    }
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
    let result = run(&cli).await;
    #[cfg(target_os = "macos")]
    if matches!(cli.command, Command::Serve { menu_bar: true, .. })
        && let Err(error) = &result
    {
        menu_bar::report_error(error);
    }
    result
}

async fn run(cli: &Cli) -> anyhow::Result<()> {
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
    match &cli.command {
        Command::Openapi { json } => {
            if *json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&nt_bridge::openapi::document())?
                );
            } else {
                print!("{}", nt_bridge::openapi::yaml());
            }
            return Ok(());
        }
        Command::Skill { topic, install } => {
            if let Some(dir) = install {
                let written = nt_bridge::guide::install(dir)?;
                println!(
                    "Installed disting-nt-operator skill ({} files) to {}",
                    written.len(),
                    dir.display()
                );
            } else if let Some(name) = topic {
                let t = nt_bridge::guide::find_topic(name).ok_or_else(|| {
                    let valid = nt_bridge::guide::TOPICS
                        .iter()
                        .map(|t| t.id)
                        .collect::<Vec<_>>()
                        .join(", ");
                    anyhow::anyhow!("unknown skill topic \"{name}\"; valid topics: {valid}")
                })?;
                print!("{}", t.content);
            } else {
                print!("{}", nt_bridge::guide::SKILL_MD);
            }
            return Ok(());
        }
        Command::Version => {
            println!("nt-bridge {}", env!("CARGO_PKG_VERSION"));
            return Ok(());
        }
        _ => {}
    }
    let cfg = Config::load(cli.config.as_deref())?;
    match &cli.command {
        Command::Serve {
            listen, token_file, ..
        } => serve(cli, &cfg, *listen, token_file.clone()).await,
        Command::List => list(cli, &cfg).await,
        Command::Openapi { .. } | Command::Skill { .. } | Command::Version => unreachable!(),
    }
}
