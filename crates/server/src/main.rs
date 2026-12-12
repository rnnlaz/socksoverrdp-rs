mod channel;

use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use clap::Parser;
use mux::ChannelIo;
use mux::ControlIo;
use mux::MuxConfig;
use shape::ShapeConfig;
use tokio::sync::mpsc;
use tokio::sync::watch;
use tracing::error;
use tracing::info;
use tracing::warn;
use tracing_subscriber::EnvFilter;

use crate::channel::DynamicChannel;

const CHANNEL_QUEUE_CAPACITY: usize = 256;
const CONTROL_QUEUE_CAPACITY: usize = 64;

#[derive(Debug, Parser)]
#[command(
    name = "RdpSessionHelper",
    about = "RDP Dynamic Virtual Channel SOCKS relay"
)]
struct Cli {
    /// Enable info-level logging
    #[arg(short = 'v', long)]
    verbose: bool,

    /// Enable debug-level logging
    #[arg(short = 'd', long)]
    debug: bool,

    /// Sustained channel rate in KiB/s (0 disables pacing)
    #[arg(long, default_value_t = 512)]
    rate: u64,

    /// Token bucket burst depth in KiB
    #[arg(long, default_value_t = 64)]
    burst: u64,

    /// Largest frame payload in bytes, jittered downward (0 disables jittered splitting)
    #[arg(long, default_value_t = 1400)]
    chunk: usize,

    /// Longest random pause between chunks in milliseconds
    #[arg(long, default_value_t = 4)]
    jitter: u64,

    /// Disable bidirectional plain-text clipboard synchronization
    #[arg(long)]
    no_clipboard: bool,
}

impl Cli {
    fn to_shape_config(&self) -> ShapeConfig {
        let mut shape = ShapeConfig {
            rate: self.rate.saturating_mul(1024),
            burst: self.burst.saturating_mul(1024),
            max_chunk: self.chunk,
            jitter: Duration::from_millis(self.jitter),
            ..ShapeConfig::default()
        };
        if self.chunk > 0 && self.chunk < shape.min_chunk {
            shape.min_chunk = (self.chunk / 2).max(1);
        }
        shape
    }
}

fn init_logging(cli: &Cli) {
    let default_level = if cli.debug {
        "debug"
    } else if cli.verbose {
        "info"
    } else {
        "warn"
    };
    let filter =
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(default_level));
    tracing_subscriber::fmt().with_env_filter(filter).init();
}

#[tokio::main]
async fn main() -> ExitCode {
    let cli = Cli::parse();
    init_logging(&cli);

    let channel = match DynamicChannel::open() {
        Ok(ch) => Arc::new(ch),
        Err(err) => {
            if err.raw_os_error() == Some(31) {
                error!("session channel unavailable: client agent missing (error 31)");
            } else {
                error!(error = %err, "session channel unavailable");
            }
            return ExitCode::FAILURE;
        }
    };
    info!("session channel established");

    let (inbound_tx, inbound_rx) = mpsc::channel::<Bytes>(CHANNEL_QUEUE_CAPACITY);
    let (outbound_tx, mut outbound_rx) = mpsc::channel::<Bytes>(CHANNEL_QUEUE_CAPACITY);
    let (shutdown_tx, shutdown_rx) = watch::channel(false);

    let reader_channel = Arc::clone(&channel);
    let reader_task = tokio::task::spawn_blocking(move || {
        loop {
            match reader_channel.read_pdu() {
                Ok(pdu) if pdu.is_empty() => continue,
                Ok(pdu) => {
                    if inbound_tx.blocking_send(pdu).is_err() {
                        break;
                    }
                }
                Err(err) => {
                    warn!(error = %err, "DVC read loop ended");
                    break;
                }
            }
        }
    });

    let writer_channel = Arc::clone(&channel);
    let writer_task = tokio::task::spawn_blocking(move || {
        while let Some(frame) = outbound_rx.blocking_recv() {
            if let Err(err) = writer_channel.write_raw(&frame) {
                warn!(error = %err, "DVC write failed");
                break;
            }
        }
    });

    let ctrl_channel = Arc::clone(&channel);
    let ctrl_shutdown = shutdown_tx.clone();
    tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            info!("Ctrl+C received, shutting down gracefully");
            let _ = ctrl_shutdown.send(true);
            ctrl_channel.cancel_io();
        }
    });

    let (control, clipboard_task) = if cli.no_clipboard {
        (None, None)
    } else {
        let (in_tx, in_rx) = mpsc::channel::<Bytes>(CONTROL_QUEUE_CAPACITY);
        let (out_tx, out_rx) = mpsc::channel::<Bytes>(CONTROL_QUEUE_CAPACITY);
        let task = clipboard::spawn_sync(in_rx, out_tx, shutdown_rx.clone());
        info!("clipboard synchronization enabled");
        (
            Some(ControlIo {
                inbound: in_tx,
                outbound: out_rx,
            }),
            Some(task),
        )
    };

    let config = MuxConfig {
        shape: cli.to_shape_config(),
        ..MuxConfig::default()
    };
    let io = ChannelIo {
        inbound: inbound_rx,
        outbound: outbound_tx,
    };

    let exit = match mux::run_server(io, control, config, shutdown_rx).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            error!(error = %err, "multiplexer exited with error");
            ExitCode::FAILURE
        }
    };

    let _ = shutdown_tx.send(true);
    channel.cancel_io();
    if let Some(task) = clipboard_task {
        let _ = task.await;
    }
    let _ = reader_task.await;
    let _ = writer_task.await;
    exit
}
