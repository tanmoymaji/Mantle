mod fuse;
pub mod layers;
use anyhow::Context;
use clap::Parser;
use fuser::MountOption;
use log::{error, info};

#[derive(Parser)]
#[command(name = "mantle")]
#[command(about = "Mantle: A fault-tolerant, hybrid overlay file system", long_about = None)]
struct Cli {
    /// Source directory (backend)
    #[arg(short, long)]
    source: String,

    /// Mount point
    #[arg(short, long)]
    mountpoint: String,

    /// API Server port for flush triggers
    #[arg(short, long, default_value_t = 3030)]
    port: u16,

    /// Optional NVMe directory for persistent LayerC + overlay WAL state
    #[arg(long)]
    state_dir: Option<String>,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();

    let cli = Cli::parse();

    // Create the mountpoint directory if it does not exist
    if let Err(e) = std::fs::create_dir_all(&cli.mountpoint) {
        anyhow::bail!(
            "Could not create mountpoint directory {}: {}",
            cli.mountpoint,
            e
        );
    }

    info!("Mounting Mantle from {} to {}", cli.source, cli.mountpoint);

    let options = vec![MountOption::FSName("mantle".to_string())];

    let resumed = match layers::flush::resume_interrupted_flush(&cli.source) {
        Ok(r) => r,
        Err(e) => anyhow::bail!("Failed to resume interrupted flush in {}: {}", cli.source, e),
    };

    let layer_m = std::sync::Arc::new(parking_lot::RwLock::new(layers::LayerM::new(&cli.source)?));
    layers::LayerM::start_background_fetch(layer_m.clone());

    let state_dir = cli
        .state_dir
        .as_deref()
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| layers::wal::default_state_dir(&cli.source));
    let overlay = std::sync::Arc::new(
        layers::MantleOverlay::with_nvme_state(state_dir, &layer_m.read(), resumed)
            .context("failed to initialize persistent Mantle overlay")?,
    );

    let global_lock = std::sync::Arc::new(parking_lot::RwLock::new(()));
    let fs = fuse::MantleFS::new(layer_m.clone(), overlay.clone(), global_lock.clone());

    let _session = fuser::spawn_mount2(fs, &cli.mountpoint, &options)?;

    let source = cli.source.clone();
    let port = cli.port;
    let flush_gate = std::sync::Arc::new(tokio::sync::Mutex::new(()));
    tokio::spawn(async move {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = match TcpListener::bind(("127.0.0.1", port)).await {
            Ok(l) => l,
            Err(e) => {
                error!("Failed to bind API server to 127.0.0.1:{}: {}", port, e);
                return;
            }
        };
        info!("API Server listening on http://127.0.0.1:{}", port);

        loop {
            match listener.accept().await {
                Ok((mut socket, _)) => {
                    let source = source.clone();
                    let lm = layer_m.clone();
                    let oc = overlay.clone();
                    let lk = global_lock.clone();
                    let gate = flush_gate.clone();

                    tokio::spawn(async move {
                        let mut buf = [0u8; 1024];
                        let n = socket.read(&mut buf).await.unwrap_or(0);
                        let req_line = std::str::from_utf8(&buf[..n])
                            .unwrap_or("")
                            .lines()
                            .next()
                            .unwrap_or("");
                        let is_flush = req_line.starts_with("POST /flush")
                            || req_line.starts_with("GET /flush");
                        let is_resume = req_line.starts_with("POST /resume")
                            || req_line.starts_with("GET /resume");

                        if !is_flush && !is_resume {
                            let _ = socket
                                .write_all(b"HTTP/1.1 404 Not Found\r\nConnection: close\r\nContent-Length: 9\r\n\r\nNot Found")
                                .await;
                            return;
                        }

                        let _flush_guard = gate.lock().await;
                        let resp: &[u8] = if is_resume {
                            info!("API triggered resume_flush_live!");
                            let outcome = tokio::task::spawn_blocking(move || {
                                layers::flush::resume_flush_live(&source, &lm, &oc, &lk)
                            })
                            .await
                            .unwrap_or(layers::flush::ResumeOutcome::Failed);

                            match outcome {
                                layers::flush::ResumeOutcome::Resumed => {
                                    b"HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: 8\r\n\r\nRESUMED\n"
                                }
                                layers::flush::ResumeOutcome::NothingToResume => {
                                    b"HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: 18\r\n\r\nNOTHING TO RESUME\n"
                                }
                                layers::flush::ResumeOutcome::ResumedRescanFailed => {
                                    b"HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: 24\r\n\r\nRESUMED (RESCAN FAILED)\n"
                                }
                                layers::flush::ResumeOutcome::Failed => {
                                    b"HTTP/1.1 500 Internal Server Error\r\nConnection: close\r\nContent-Length: 14\r\n\r\nRESUME FAILED\n"
                                }
                            }
                        } else {
                            info!("API triggered flush_to_backend!");
                            let outcome = tokio::task::spawn_blocking(move || {
                                layers::flush::flush_to_backend(&source, &lm, &oc, &lk)
                            })
                            .await
                            .unwrap_or(layers::flush::FlushOutcome::Failed);

                            match outcome {
                                layers::flush::FlushOutcome::Committed => {
                                    b"HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: 3\r\n\r\nOK\n"
                                }
                                layers::flush::FlushOutcome::CommittedRescanFailed => {
                                    b"HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: 19\r\n\r\nOK (RESCAN FAILED)\n"
                                }
                                layers::flush::FlushOutcome::Failed => {
                                    b"HTTP/1.1 500 Internal Server Error\r\nConnection: close\r\nContent-Length: 13\r\n\r\nFLUSH FAILED\n"
                                }
                            }
                        };
                        let _ = socket.write_all(resp).await;
                    });
                }
                Err(e) => {
                    error!("API Server accept error: {}", e);
                    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                }
            }
        }
    });

    tokio::signal::ctrl_c().await?;
    info!("Ctrl-C received, unmounting and exiting...");

    Ok(())
}
