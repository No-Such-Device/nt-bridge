//! Private pipes to the desktop apps. No control endpoint or credentials in the GUI.
use nt_bridge::registry::Registry;
use serde_json::json;
use std::io::{Read, Write};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

/// The app closes its pipe on Disconnect. The OS does the same if the app dies.
pub fn watch_parent(cancel: CancellationToken) {
    std::thread::spawn(move || {
        let _ = std::io::stdin().read(&mut [0]);
        cancel.cancel();
        // Bound graceful shutdown even if an HTTP client holds a request open.
        std::thread::sleep(Duration::from_secs(5));
        std::process::exit(0);
    });
}

/// Snapshot cached session health only. Never wake the NT to update the icon.
pub async fn report(listen: SocketAddr, registry: Arc<Registry>) {
    let mut previous = None;
    loop {
        let nts: Vec<_> = registry.all().iter().map(|nt| nt.list_item()).collect();
        if previous.as_ref() != Some(&nts) {
            let status = json!({ "listen": listen, "nts": nts });
            if writeln!(std::io::stdout(), "{status}").is_err() {
                return;
            }
            previous = Some(nts);
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

pub fn report_error(error: &anyhow::Error) {
    // Keep multiline diagnostics (including TOML source) out of the menu.
    let status = json!({ "error": error.to_string().lines().next() });
    let _ = writeln!(std::io::stdout(), "{status}");
}
