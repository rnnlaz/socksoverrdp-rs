//! Platform-independent async stream multiplexer for SocksOverRDP.

mod client;
mod server;

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;

use bytes::Bytes;
use bytes::BytesMut;
use protocol::Frame;
use protocol::MAX_PAYLOAD_SIZE;
use protocol::ProtocolError;
use shape::ShapeConfig;
use shape::Shaper;
use thiserror::Error;
use tokio::sync::Mutex;
use tokio::sync::mpsc;
use tokio::sync::mpsc::error::TrySendError;
use tokio::sync::watch;
use tokio::time;
use tracing::warn;

pub use crate::client::run_client;
pub use crate::server::run_server;

#[derive(Debug, Error)]
pub enum MuxError {
    #[error("protocol decode error: {0}")]
    Protocol(#[from] ProtocolError),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}

/// Raw byte-chunk boundary between the multiplexer and an underlying virtual channel transport.
#[derive(Debug)]
pub struct ChannelIo {
    pub inbound: mpsc::Receiver<Bytes>,
    pub outbound: mpsc::Sender<Bytes>,
}

/// Optional bidirectional control stream (`conn_id = 0`) multiplexed alongside SOCKS connections.
#[derive(Debug)]
pub struct ControlIo {
    pub inbound: mpsc::Sender<Bytes>,
    pub outbound: mpsc::Receiver<Bytes>,
}

#[derive(Debug, Clone, Copy)]
pub struct MuxConfig {
    pub shape: ShapeConfig,
    pub conn_queue_capacity: usize,
    pub outbound_queue_capacity: usize,
    pub connect_timeout: Duration,
    pub handshake_timeout: Duration,
    pub write_timeout: Duration,
}

impl Default for MuxConfig {
    fn default() -> Self {
        Self {
            shape: ShapeConfig::default(),
            conn_queue_capacity: 64,
            outbound_queue_capacity: 256,
            connect_timeout: Duration::from_secs(15),
            handshake_timeout: Duration::from_secs(15),
            write_timeout: Duration::from_secs(10),
        }
    }
}

#[derive(Debug)]
pub(crate) struct OutboundMsg {
    pub conn_id: u32,
    pub close: bool,
    pub payload: Bytes,
}

#[derive(Debug, Clone)]
pub(crate) struct FrameWriter {
    tx: mpsc::Sender<OutboundMsg>,
}

impl FrameWriter {
    pub(crate) async fn send_data(&self, conn_id: u32, payload: Bytes) -> bool {
        if payload.is_empty() {
            return true;
        }
        self.tx
            .send(OutboundMsg {
                conn_id,
                close: false,
                payload,
            })
            .await
            .is_ok()
    }

    pub(crate) async fn send_close(&self, conn_id: u32) {
        let _ = self
            .tx
            .send(OutboundMsg {
                conn_id,
                close: true,
                payload: Bytes::new(),
            })
            .await;
    }

    pub(crate) async fn send_data_and_close(&self, conn_id: u32, payload: Bytes) {
        let _ = self
            .tx
            .send(OutboundMsg {
                conn_id,
                close: true,
                payload,
            })
            .await;
    }
}

pub(crate) fn spawn_writer(
    outbound: mpsc::Sender<Bytes>,
    config: MuxConfig,
    mut shutdown: watch::Receiver<bool>,
) -> (FrameWriter, tokio::task::JoinHandle<()>) {
    let (tx, mut rx) = mpsc::channel::<OutboundMsg>(config.outbound_queue_capacity);
    let mut shaper = Shaper::new(config.shape.cap_chunk(MAX_PAYLOAD_SIZE));

    let handle = tokio::spawn(async move {
        let mut wire_buf = BytesMut::with_capacity(protocol::HEADER_SIZE + MAX_PAYLOAD_SIZE);

        loop {
            let msg = tokio::select! {
                biased;
                _ = wait_shutdown(&mut shutdown) => break,
                maybe = rx.recv() => match maybe {
                    Some(msg) => msg,
                    None => break,
                },
            };

            let ranges = shaper.split(msg.payload.len());
            if ranges.is_empty() {
                if !msg.close {
                    continue;
                }
                if !encode_and_send(&Frame::close(msg.conn_id), &mut wire_buf, &outbound).await {
                    break;
                }
                continue;
            }

            let last = ranges.len() - 1;
            let mut failed = false;
            for (index, range) in ranges.into_iter().enumerate() {
                let delay = shaper.reserve(range.len(), Instant::now());
                if !delay.is_zero() {
                    tokio::select! {
                        biased;
                        _ = wait_shutdown(&mut shutdown) => {
                            failed = true;
                            break;
                        }
                        _ = time::sleep(delay) => {}
                    }
                }

                let chunk = msg.payload.slice(range);
                let frame = Frame {
                    conn_id: msg.conn_id,
                    close: msg.close && index == last,
                    payload: chunk,
                };
                if !encode_and_send(&frame, &mut wire_buf, &outbound).await {
                    failed = true;
                    break;
                }
            }

            if failed {
                break;
            }
        }
    });

    (FrameWriter { tx }, handle)
}

async fn encode_and_send(
    frame: &Frame,
    buf: &mut BytesMut,
    outbound: &mpsc::Sender<Bytes>,
) -> bool {
    buf.clear();
    if let Err(err) = frame.encode_into(buf) {
        warn!(conn_id = frame.conn_id, error = %err, "failed to encode frame");
        return false;
    }
    outbound.send(buf.split().freeze()).await.is_ok()
}

pub(crate) async fn wait_shutdown(shutdown: &mut watch::Receiver<bool>) {
    if *shutdown.borrow() {
        return;
    }
    while shutdown.changed().await.is_ok() {
        if *shutdown.borrow() {
            return;
        }
    }
}

pub(crate) type ConnMap = Arc<Mutex<HashMap<u32, mpsc::Sender<Frame>>>>;

pub(crate) fn spawn_control_pump(
    mut outbound: mpsc::Receiver<Bytes>,
    writer: FrameWriter,
    mut shutdown: watch::Receiver<bool>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            let payload = tokio::select! {
                biased;
                _ = wait_shutdown(&mut shutdown) => break,
                maybe = outbound.recv() => match maybe {
                    Some(data) => data,
                    None => break,
                },
            };
            if !writer.send_data(protocol::CONTROL_CONN_ID, payload).await {
                break;
            }
        }
    })
}

pub(crate) async fn deliver_control(
    tx: &mpsc::Sender<Bytes>,
    payload: Bytes,
    write_timeout: Duration,
) {
    if payload.is_empty() {
        return;
    }
    match tx.try_send(payload) {
        Ok(()) => {}
        Err(TrySendError::Full(payload)) => {
            if time::timeout(write_timeout, tx.send(payload))
                .await
                .is_err()
            {
                warn!("control stream queue stalled; dropping frame");
            }
        }
        Err(TrySendError::Closed(_)) => {}
    }
}

/// Delivers a decoded frame to a connection queue without letting one stalled peer wedge the
/// demux loop indefinitely.
pub(crate) async fn deliver_frame(
    conn_id: u32,
    tx: &mpsc::Sender<Frame>,
    frame: Frame,
    write_timeout: Duration,
    conns: &ConnMap,
    writer: &FrameWriter,
) {
    match tx.try_send(frame) {
        Ok(()) => {}
        Err(TrySendError::Full(frame)) => {
            if time::timeout(write_timeout, tx.send(frame)).await.is_err() {
                warn!(conn_id, "connection queue stalled; closing stream");
                conns.lock().await.remove(&conn_id);
                writer.send_close(conn_id).await;
            }
        }
        Err(TrySendError::Closed(_)) => {
            conns.lock().await.remove(&conn_id);
        }
    }
}
