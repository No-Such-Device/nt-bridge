use clap::{Parser, Subcommand};
use nt_bridge::discovery::{self, Found};
use nt_bridge::platform::{self, UsbNt};
use nt_bridge::session::SessionConfig;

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
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// List the NTs connected to this machine.
    List {
        /// Try every SysEx ID on each port, to find several NTs on one port.
        #[arg(long)]
        scan_all_ids: bool,
    },
    /// Print the Bridge's version.
    Version,
}

struct Row {
    name: String,
    nt: UsbNt,
    found: Option<Found>,
}

fn status(found: &Option<Found>) -> &'static str {
    match found {
        None => "no reply",
        Some(f) if f.firmware.as_ref().is_some_and(|fw| fw.supported()) => "supported",
        Some(_) => "unsupported",
    }
}

fn ports(cli: &Cli) -> anyhow::Result<Vec<UsbNt>> {
    let mut nts = platform::list();
    if let Some(p) = &cli.port {
        nts.retain(|n| n.port_name.contains(p.as_str()));
        if nts.is_empty() {
            // Not a recognised NT port: any MIDI port by name, without a serial.
            nts = platform::by_port_name(p)?;
        }
    }
    if let Some(want) = &cli.nt {
        nts.retain(|n| n.default_name() == *want || n.identity() == *want);
    }
    Ok(nts)
}

async fn list(cli: &Cli, scan_all_ids: bool) -> anyhow::Result<()> {
    let nts = ports(cli)?;
    if nts.is_empty() {
        println!("No disting NT found.");
        return Ok(());
    }
    let mut rows = Vec::new();
    for nt in nts {
        let (session, _guard) =
            platform::open(&nt, cli.sysex_id.unwrap_or(0), SessionConfig::default())?;
        let found = match cli.sysex_id {
            Some(id) => {
                discovery::probe(&session, id, Some(SessionConfig::default().reply_timeout))
                    .await
                    .into_iter()
                    .collect()
            }
            None => discovery::discover(&session, None, scan_all_ids).await,
        };
        let several = found.len() > 1;
        if found.is_empty() {
            rows.push(Row {
                name: nt.default_name(),
                nt: nt.clone(),
                found: None,
            });
        }
        for f in found {
            let name = if several {
                format!("{}-{}", nt.default_name(), f.sysex_id)
            } else {
                nt.default_name()
            };
            rows.push(Row {
                name,
                nt: nt.clone(),
                found: Some(f),
            });
        }
    }
    println!(
        "{:<12} {:<14} {:<10} {:<16} {:>7}  {:<14} STATUS",
        "NAME", "SERIAL", "DEVICE ID", "PORT", "SYSEX", "FIRMWARE"
    );
    for r in rows {
        println!(
            "{:<12} {:<14} {:<10} {:<16} {:>7}  {:<14} {}",
            r.name,
            r.nt.serial.as_deref().unwrap_or("-"),
            format!("{:08x}", r.nt.device_unique_id),
            r.nt.port_name,
            r.found
                .as_ref()
                .map_or("-".to_string(), |f| f.sysex_id.to_string()),
            r.found.as_ref().map_or("-", |f| f.version.as_str()),
            status(&r.found),
        );
    }
    Ok(())
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "warn".into()),
        )
        .init();
    let cli = Cli::parse();
    match &cli.command {
        Command::List { scan_all_ids } => list(&cli, *scan_all_ids).await,
        Command::Version => {
            println!("nt-bridge {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
    }
}
