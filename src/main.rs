mod api;
#[cfg(test)]
mod bench;
mod board;
mod disk;
mod engine;
mod http;
mod job;
mod link;
mod rate;
mod ticket;
mod wire;

use anyhow::{Context, Result};
use clap::Parser;
use std::net::SocketAddr;
use std::path::PathBuf;

/// Download one file over several machines' internet connections, then merge
/// it over the local network.
#[derive(Parser)]
#[command(version)]
struct Cli {
    /// Folder for downloads [default: your Downloads folder]
    #[arg(long)]
    dir: Option<PathBuf>,
    /// Folder for settings and progress [default: .braid in your home folder]
    #[arg(long)]
    data: Option<PathBuf>,
    /// Address of the web interface. It has no password, so think twice
    /// before making it reachable from other machines.
    #[arg(long, default_value = "127.0.0.1:7717")]
    ui: SocketAddr,
    /// Port for connections from other machines
    #[arg(long, default_value_t = link::PORT)]
    peer_port: u16,
    /// Name shown to other machines [default: this computer's name]
    #[arg(long)]
    name: Option<String>,
    /// Do not open the web interface in a browser
    #[arg(long)]
    no_open: bool,
}

/// Select the TLS library. `ring` builds everywhere without extra tools; it is
/// marked deprecated only because it lacks post-quantum key exchange.
#[allow(deprecated)]
fn use_ring() {
    let _ = rustls::crypto::ring::default_provider().install_default();
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    use_ring();
    let home = std::env::home_dir().context("could not find your home folder")?;
    let name = || gethostname::gethostname().to_string_lossy().trim_end_matches(".local").to_string();
    let defaults = engine::Settings {
        name: cli.name.clone().unwrap_or_else(name),
        dir: cli.dir.clone().unwrap_or_else(|| home.join("Downloads")),
        ..Default::default()
    };
    let ui = tokio::net::TcpListener::bind(cli.ui)
        .await
        .with_context(|| format!("could not open {}. Is braid already running?", cli.ui))?;
    let eng = engine::Engine::open(cli.data.unwrap_or_else(|| home.join(".braid")), defaults)?;
    // Options given on the command line win over saved settings.
    let mut s = eng.settings();
    s.dir = cli.dir.unwrap_or(s.dir);
    s.name = cli.name.unwrap_or(s.name);
    if s != eng.settings() {
        eng.configure(s)?;
    }
    link::start(eng.clone(), cli.peer_port, true).await?;

    let url = format!("http://{}", ui.local_addr()?);
    println!("braid is running at {url}");
    println!("Press Ctrl+C to stop. Downloads resume where they left off.");
    if !cli.no_open {
        open_browser(&url);
    }
    let app = api::router(eng.clone());
    tokio::select! {
        r = axum::serve(ui, app) => r?,
        _ = stop() => {}
    }
    tokio::task::spawn_blocking(move || eng.save_all()).await?;
    Ok(())
}

fn open_browser(url: &str) {
    use std::process::Command;
    let _ = if cfg!(windows) {
        Command::new("rundll32").args(["url.dll,FileProtocolHandler", url]).spawn()
    } else if cfg!(target_os = "macos") {
        Command::new("open").arg(url).spawn()
    } else {
        Command::new("xdg-open").arg(url).spawn()
    };
}

async fn stop() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        if let Ok(mut term) = signal(SignalKind::terminate()) {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = term.recv() => {}
            }
            return;
        }
    }
    let _ = tokio::signal::ctrl_c().await;
}
