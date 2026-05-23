mod peer;
mod refs;
mod room;
mod signaling;
mod transport;
mod watcher;
mod whitelist;

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{anyhow, Context, Result};
use clap::Parser;
use tokio::sync::Mutex;
use tracing::info;

use crate::peer::HostPeer;
use crate::room::Credentials;
use crate::signaling::SignalingClient;
use crate::transport::FileServer;
use crate::watcher::FileWatcher;
use crate::whitelist::Whitelist;

#[derive(Parser, Debug)]
#[command(
    name = "mdview",
    about = "Preview Markdown in a browser over WebRTC",
    version
)]
struct Args {
    /// Markdown file to view.
    file: PathBuf,

    /// Don't open the URL in a browser.
    #[arg(long)]
    no_open: bool,

    /// Signaling endpoint (https origin).
    #[arg(long, default_value = "https://mdview.fdbm.dev")]
    signal: String,

    /// How long to wait (seconds) for a viewer to connect before exiting.
    #[arg(long, default_value_t = 300)]
    timeout: u64,

    /// Watch served files and live-reload the viewer when they change.
    #[arg(long)]
    watch: bool,

    /// Increase log verbosity. -v shows info, -vv debug, -vvv trace.
    #[arg(short, long, action = clap::ArgAction::Count)]
    verbose: u8,
}

#[tokio::main(flavor = "multi_thread", worker_threads = 2)]
async fn main() -> Result<()> {
    let args = Args::parse();
    init_tracing(args.verbose);

    let abs_target = std::fs::canonicalize(&args.file)
        .with_context(|| format!("cannot open {}", args.file.display()))?;
    if !abs_target.is_file() {
        return Err(anyhow!("{} is not a regular file", abs_target.display()));
    }

    let creds = Credentials::generate();
    let url = creds.viewer_url(&args.signal);
    eprintln!();
    eprintln!("  ▸ Open this URL:");
    eprintln!("    {}", url);
    eprintln!();
    eprintln!("  (URL contains a one-time token — the first opener wins.)");
    eprintln!();

    if !args.no_open {
        let _ = open::that_detached(&url);
    }

    let watcher = if args.watch {
        let w = FileWatcher::new().context("init file watcher")?;
        w.watch(&abs_target).await;
        Some(w)
    } else {
        None
    };

    let whitelist = Arc::new(Mutex::new(Whitelist::new()));
    whitelist.lock().await.add(abs_target.clone());

    let mut signaling = SignalingClient::connect_host(&args.signal, &creds)
        .await
        .context("signaling connect")?;

    info!("waiting for viewer (timeout: {}s)", args.timeout);
    tokio::select! {
        msg = signaling.recv() => match msg {
            Ok(Some(m)) if m.get("type").and_then(|v| v.as_str()) == Some("peer-joined") => {
                info!("viewer joined; starting WebRTC handshake");
            }
            other => return Err(anyhow!("expected peer-joined, got {:?}", other)),
        },
        _ = tokio::time::sleep(std::time::Duration::from_secs(args.timeout)) => {
            return Err(anyhow!("timed out waiting for viewer"));
        }
    }

    let peer = HostPeer::new().await.context("creating peer connection")?;
    let data_channel = peer.create_data_channel().await?;
    peer.run_signaling(&mut signaling).await?;

    info!("waiting for data channel to open");
    data_channel.wait_open().await?;
    info!("data channel open");

    // Tell signaling we're ready; Worker will tear room down after 30s.
    signaling
        .send_json(&serde_json::json!({"type": "ready"}))
        .await
        .ok();
    let _ = signaling.close().await;

    let server = FileServer::new(abs_target.clone(), whitelist, watcher.clone());
    let serve_done = tokio::spawn({
        let server = server.clone();
        let dc = data_channel.clone();
        async move { server.run(dc).await }
    });

    // Forward debounced file-change events to the viewer so it can re-fetch
    // the current document. Only runs under --watch.
    let reload_done = watcher.map(|watcher| {
        let dc = data_channel.clone();
        tokio::spawn(async move {
            while let Some(path) = watcher.recv().await {
                let posix = path.to_string_lossy().replace('\\', "/");
                let msg = serde_json::json!({"type": "changed", "path": posix});
                if let Ok(s) = serde_json::to_string(&msg) {
                    if dc.send_text(s).await.is_err() {
                        break;
                    }
                }
            }
        })
    });

    // Wait for either: data channel closed, or peer connection failed, or ctrl-c.
    tokio::select! {
        _ = data_channel.wait_close() => info!("data channel closed by viewer"),
        _ = tokio::signal::ctrl_c() => info!("interrupted"),
    }

    serve_done.abort();
    if let Some(h) = reload_done {
        h.abort();
    }
    peer.close().await;
    Ok(())
}

fn init_tracing(verbose: u8) {
    // mdview level, plus a webrtc level that's one step quieter so the
    // library's chattier warnings (link-local IPv6 bind, DTLS extension
    // mismatch, IPv6 STUN unreachable, etc.) don't pollute normal runs.
    let (app_level, lib_level) = match verbose {
        0 => ("info", "off"),
        1 => ("info", "error"),
        2 => ("debug", "warn"),
        _ => ("trace", "debug"),
    };
    let directives = [
        format!("mdview={app_level}"),
        format!("webrtc={lib_level}"),
        format!("webrtc_ice={lib_level}"),
        format!("webrtc_dtls={lib_level}"),
        format!("webrtc_sctp={lib_level}"),
        format!("webrtc_mdns={lib_level}"),
        format!("interceptor={lib_level}"),
        format!("sctp={lib_level}"),
    ]
    .join(",");
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new(directives));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .with_writer(std::io::stderr)
        .try_init();
}
