use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::AtomicU32;
use std::sync::atomic::Ordering;

use bytes::BytesMut;
use protocol::Frame;
use protocol::FrameDecoder;
use protocol::MAX_PAYLOAD_SIZE;
use tokio::io::AsyncReadExt;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpListener;
use tokio::net::TcpStream;
use tokio::sync::Mutex;
use tokio::sync::mpsc;
use tokio::sync::watch;
use tracing::Instrument;
use tracing::debug;
use tracing::info_span;
use tracing::warn;

use crate::ChannelIo;
use crate::ConnMap;
use crate::ControlIo;
use crate::FrameWriter;
use crate::MuxConfig;
use crate::MuxError;
use crate::deliver_control;
use crate::deliver_frame;
use crate::spawn_control_pump;
use crate::spawn_writer;
use crate::wait_shutdown;

/// Runs the client-side multiplexer: accepts local TCP connections on `listener` and relays them
/// over the virtual channel until the channel closes or shutdown is signaled.
pub async fn run_client(
    listener: TcpListener,
    mut io: ChannelIo,
    control: Option<ControlIo>,
    config: MuxConfig,
    mut shutdown: watch::Receiver<bool>,
) -> Result<(), MuxError> {
    let (writer, writer_handle) = spawn_writer(io.outbound, config, shutdown.clone());
    let (control_in, control_handle) = match control {
        Some(ctrl) => {
            let handle = spawn_control_pump(ctrl.outbound, writer.clone(), shutdown.clone());
            (Some(ctrl.inbound), Some(handle))
        }
        None => (None, None),
    };
    let conns: ConnMap = Arc::new(Mutex::new(HashMap::new()));
    let next_conn_id = Arc::new(AtomicU32::new(1));

    let accept_conns = Arc::clone(&conns);
    let accept_writer = writer.clone();
    let mut accept_shutdown = shutdown.clone();
    let accept_handle = tokio::spawn(async move {
        loop {
            let stream = tokio::select! {
                biased;
                _ = wait_shutdown(&mut accept_shutdown) => break,
                res = listener.accept() => match res {
                    Ok((stream, peer)) => {
                        debug!(%peer, "accepted local client connection");
                        stream
                    }
                    Err(err) => {
                        warn!(error = %err, "local TCP accept failed");
                        break;
                    }
                },
            };

            let conn_id = alloc_conn_id(&next_conn_id);
            let (tx, rx) = mpsc::channel(config.conn_queue_capacity);
            accept_conns.lock().await.insert(conn_id, tx);

            let conns_clone = Arc::clone(&accept_conns);
            let writer_clone = accept_writer.clone();
            let conn_shutdown = accept_shutdown.clone();
            let span = info_span!("client_conn", conn_id = format_args!("{conn_id:08x}"));

            tokio::spawn(
                async move {
                    relay_local_stream(conn_id, stream, rx, writer_clone, conn_shutdown).await;
                    conns_clone.lock().await.remove(&conn_id);
                }
                .instrument(span),
            );
        }
    });

    let mut decoder = FrameDecoder::new();
    let result = 'demux: loop {
        let chunk = tokio::select! {
            biased;
            _ = wait_shutdown(&mut shutdown) => break Ok(()),
            maybe = io.inbound.recv() => match maybe {
                Some(data) => data,
                None => break Ok(()),
            },
        };

        if chunk.is_empty() {
            continue;
        }

        decoder.push(&chunk);
        loop {
            match decoder.next_frame() {
                Ok(Some(frame)) => {
                    let conn_id = frame.conn_id;
                    if conn_id == protocol::CONTROL_CONN_ID {
                        if let Some(tx) = &control_in {
                            deliver_control(tx, frame.payload, config.write_timeout).await;
                        }
                        continue;
                    }
                    let tx = conns.lock().await.get(&conn_id).cloned();
                    if let Some(tx) = tx {
                        deliver_frame(conn_id, &tx, frame, config.write_timeout, &conns, &writer)
                            .await;
                    }
                }
                Ok(None) => break,
                Err(err) => break 'demux Err(MuxError::Protocol(err)),
            }
        }
    };

    accept_handle.abort();
    if let Some(handle) = control_handle {
        handle.abort();
    }
    conns.lock().await.clear();
    drop(writer);
    let _ = writer_handle.await;
    result
}

fn alloc_conn_id(next: &AtomicU32) -> u32 {
    loop {
        let id = next.fetch_add(1, Ordering::Relaxed);
        if id != protocol::CONTROL_CONN_ID {
            return id;
        }
    }
}

async fn relay_local_stream(
    conn_id: u32,
    stream: TcpStream,
    mut rx: mpsc::Receiver<Frame>,
    writer: FrameWriter,
    mut shutdown: watch::Receiver<bool>,
) {
    let (mut reader, mut tcp_writer) = stream.into_split();

    let writer_up = writer.clone();
    let mut shutdown_up = shutdown.clone();
    let local_to_channel = async move {
        let mut buf = BytesMut::with_capacity(MAX_PAYLOAD_SIZE);
        loop {
            buf.clear();
            let read_res = tokio::select! {
                biased;
                _ = wait_shutdown(&mut shutdown_up) => break,
                res = reader.read_buf(&mut buf) => res,
            };
            match read_res {
                Ok(0) => break,
                Ok(_) => {
                    if !writer_up.send_data(conn_id, buf.split().freeze()).await {
                        break;
                    }
                }
                Err(err) => {
                    debug!(error = %err, "local TCP read error");
                    break;
                }
            }
        }
    };

    let channel_to_local = async move {
        loop {
            let frame = tokio::select! {
                biased;
                _ = wait_shutdown(&mut shutdown) => break,
                maybe = rx.recv() => match maybe {
                    Some(frame) => frame,
                    None => break,
                },
            };

            if !frame.payload.is_empty() && tcp_writer.write_all(&frame.payload).await.is_err() {
                break;
            }
            if frame.close {
                break;
            }
        }
        let _ = tcp_writer.shutdown().await;
    };

    tokio::select! {
        _ = local_to_channel => {}
        _ = channel_to_local => {}
    }

    writer.send_close(conn_id).await;
}
